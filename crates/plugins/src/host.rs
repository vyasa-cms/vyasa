//! Wasmtime host: loads plugin components with fuel + memory + epoch
//! limits, pools linked components, and isolates crashes.
//!
//! Every host import is gated by the capability broker, and every call
//! gets its own store and instance so one visitor's guest state cannot
//! reach the next.
#![allow(missing_docs)] // wasmtime bindgen output

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use vyasa_common::AppError;
use vyasa_db::repo::{PluginRow, PluginsRepo};
use wasmtime::component::HasSelf;
use wasmtime::component::{bindgen, Component, Linker};
use wasmtime::{Config, Engine, Store as WasmStore};

use crate::host::vyasa::plugin::host;

bindgen!({
    path: "wit/host.wit",
    world: "vyasa-plugin",
    imports: { default: async },
    exports: { default: async },
    require_store_data_send: true,
});

/// Bindings for the optional superset world.
///
/// Generated separately from the base world, with `host` mapped onto the
/// bindings above so the import side is not duplicated. Resolving these
/// indices is how the host asks "does this component implement v2?": a
/// plugin built against the base world simply fails the lookup once, at
/// load, and is served by the v1 path forever after.
pub mod v2 {
    wasmtime::component::bindgen!({
        path: "wit/host.wit",
        world: "vyasa-plugin-v2",
        imports: { default: async },
        exports: { default: async },
        require_store_data_send: true,
        with: {
            "vyasa:plugin/host": crate::host::vyasa::plugin::host,
        },
    });
}

/// Per-call limits applied to instantiation and invocation.
#[derive(Debug, Clone)]
pub struct HostLimits {
    /// Fuel burned per hook call (wasmtime fuel units).
    pub fuel_per_call: u64,
    /// Maximum linear memory in bytes per instance.
    pub max_memory_bytes: usize,
    /// Epoch ticks a call may span before interruption.
    pub epoch_deadline_ticks: u64,
}

/// How much a call may take. Everything except a declared extended task is
/// `Ordinary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskBudget {
    /// The configured per-call limits.
    #[default]
    Ordinary,
    /// A longer call (one minute, more fuel) for a declared task of a plugin
    /// holding `tasks:extended`.
    Extended,
}

impl HostLimits {
    /// `(fuel, epoch ticks)` for a call under `budget`.
    #[must_use]
    pub fn for_budget(&self, budget: TaskBudget) -> (u64, u64) {
        match budget {
            TaskBudget::Ordinary => (self.fuel_per_call, self.epoch_deadline_ticks),
            // 1200 ticks x 50 ms = one minute of wall clock.
            TaskBudget::Extended => (20_000_000_000, 1200),
        }
    }
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            // Roughly half a second of guest compute on commodity
            // hardware. The previous 10 billion was ~5 seconds of CPU,
            // and the epoch deadline of 10 000 ticks (50 ms each) allowed
            // over eight minutes — so neither limit bounded anything a
            // request would survive anyway.
            fuel_per_call: 1_000_000_000,
            max_memory_bytes: 64 * 1024 * 1024,
            // 40 ticks x 50 ms = a 2 second wall-clock ceiling, which
            // also catches a guest blocked on a host call rather than
            // burning fuel.
            epoch_deadline_ticks: 40,
        }
    }
}

/// The text model, as the API crate provides it. Plugins never see keys or
/// providers; they get a reply from whatever the site's Models page says is
/// the default, logged under their own name.
pub trait AiBackend: Send + Sync {
    /// One plain-text completion for `plugin_name`.
    fn complete<'a>(
        &'a self,
        plugin_name: &'a str,
        system: String,
        user: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>;
}

/// Outbound HTTP, as the API crate provides it. Keeping the client out of
/// this crate preserves the dependency direction and leaves exactly one
/// implementation to audit at the sandbox boundary.
pub trait FetchBackend: Send + Sync {
    /// GETs `url`, returning the body as text or a message.
    fn get<'a>(
        &'a self,
        url: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>;

    /// GETs `url` with request headers, returning any status as data.
    /// The default refuses, so existing backends keep compiling.
    fn get_with<'a>(
        &'a self,
        url: &'a str,
        headers: Vec<(String, String)>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<FetchReply, String>> + Send + 'a>>
    {
        let _ = (url, headers);
        Box::pin(async { Err(String::from("fetch-with is not supported by this backend")) })
    }
}

/// An answer to a plugin's GET: any status is data.
#[derive(Debug, Clone)]
pub struct FetchReply {
    /// HTTP status.
    pub status: u16,
    /// Only the headers a plugin may see, lower-cased.
    pub headers: Vec<(String, String)>,
    /// The body as text.
    pub body: String,
}

/// Longest `user` prompt a plugin may send, in characters.
pub const MAX_AI_PROMPT_CHARS: usize = 20_000;

/// Longest `system` prompt a plugin may send, in characters.
///
/// The user prompt was capped and the system prompt was not, so the cap
/// was one argument away from meaningless.
pub const MAX_AI_SYSTEM_CHARS: usize = 8_000;

/// How long a text-model call may hold a render-path hook.
///
/// Below the store's 2 s epoch deadline: a guest parked on a host call
/// is only interrupted once the call returns, so a reply that arrives
/// after the deadline both held the page and trapped the plugin.
pub const RENDER_AI_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_500);

/// Whether, and for how long, a text-model call may run in the call a
/// store is serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiWindow {
    /// Routes, actions, events and scheduled tasks: no render bound, but
    /// the call is still an import, so it gets `host-call-timeout` after
    /// 30 s (the network import bound), or sooner at the call's wall
    /// ceiling, even where the provider's own timeout is longer.
    Unbounded,
    /// Render-path hooks other than `page-html`: bounded by
    /// [`RENDER_AI_TIMEOUT`].
    Render,
    /// The `page-html` filter. Refused outright: its output is cached
    /// and shared, it runs on every page of the site, and a model reply
    /// spliced into it is text nobody reviewed going to every visitor.
    Forbidden,
}

/// Who is signed in for the request this call is serving.
///
/// Deliberately not the whole user row: a plugin gets what it needs to
/// personalise a page, never an email address or anything it could sign
/// in with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    /// User id.
    pub id: i64,
    /// Display name.
    pub display_name: String,
    /// A built-in role's name, or the slug of the custom role the
    /// account holds.
    pub role: String,
}

/// Host-side state visible to imported functions.
pub struct HostCtx {
    /// Plugin display name (used as the tracing target).
    pub plugin_name: String,
    /// Plugin row id (broker subject).
    pub plugin_id: i64,
    /// Per-instance resource limits (set at instantiation).
    pub limits: Option<wasmtime::StoreLimits>,
    /// WASI context required by the component's implicit `wasi:io/poll`.
    pub wasi: wasmtime_wasi::WasiCtx,
    /// Resource table required by the p2 IoView trait.
    pub table: wasmtime_wasi::ResourceTable,
    /// Capability broker + destination pool for brokered reads.
    pub broker: std::sync::Arc<crate::broker::Broker>,
    /// Destination database pool backing brokered reads.
    pub dest: sqlx::PgPool,
    /// The text model, when the application wired one.
    pub ai: Option<std::sync::Arc<dyn AiBackend>>,
    /// Outbound HTTP, when the application wired it.
    pub fetch: Option<std::sync::Arc<dyn FetchBackend>>,
    /// The signed-in visitor, when this call is serving one request whose
    /// output nothing caches.
    pub viewer: Option<Viewer>,
    /// How long `ai-complete` may run for this call.
    pub ai_window: AiWindow,
    /// This call's clock (guest time and host time apart), for `call-budget-ms` and for capping each import's
    /// bound at what is left of the call's wall ceiling. `None` answers 0 and leaves the bounds as they are.
    pub call_clock: Option<CallTimer>,
    /// The call's budget: an extended task counts every quota (reads,
    /// writes, fetches, fetched bytes, model calls) on its own budget.
    pub budget: TaskBudget,
}

/// How long one epoch tick lasts.
const EPOCH_TICK_MILLIS: u64 = 50;

/// How long a call may wait in host calls beyond its own guest budget: an ordinary call (a page render, a
/// request) at most 8 s more, an extended task one minute more. The wall-clock ceiling is the guest budget plus
/// this. Past it the call stops when guest code next runs (an import still waiting is not cut by the ceiling, only
/// by its own bound, which [`HostCtx::bound`] caps at what is left of the ceiling).
const fn host_wait_allowance(budget: TaskBudget) -> std::time::Duration {
    match budget {
        TaskBudget::Ordinary => std::time::Duration::from_secs(8),
        TaskBudget::Extended => std::time::Duration::from_secs(60),
    }
}

/// Where one call's time went: the guest's own, or waiting in host calls.
#[derive(Debug)]
struct CallClock {
    started: std::time::Instant,
    /// Time spent in finished host calls.
    in_host: std::time::Duration,
    /// When the outermost host call now running began.
    host_since: Option<std::time::Instant>,
    /// How many host calls are open. wasmtime brackets libcalls (`new_epoch`, `memory.grow`) in the same
    /// `CallingHost` / `ReturningFromHost` hooks as imports, and they run inside an import while it lowers its
    /// reply into the guest (`cabi_realloc`), so only the outermost pair starts and stops the host clock.
    depth: u32,
}

/// One call's clock, shared by the epoch check (which stops the call) and the imports (which read it).
#[derive(Debug, Clone)]
pub struct CallTimer {
    clock: std::sync::Arc<std::sync::Mutex<CallClock>>,
    guest_budget: std::time::Duration,
    wall_ceiling: std::time::Duration,
}

impl CallTimer {
    /// Starts a call's clock now: `guest_budget` of the guest's own time, `wall_ceiling` in all.
    #[must_use]
    pub fn start(guest_budget: std::time::Duration, wall_ceiling: std::time::Duration) -> Self {
        Self {
            clock: std::sync::Arc::new(std::sync::Mutex::new(CallClock {
                started: std::time::Instant::now(),
                in_host: std::time::Duration::ZERO,
                host_since: None,
                depth: 0,
            })),
            guest_budget,
            wall_ceiling,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CallClock> {
        self.clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How long the call may still run before the host stops it, or `None` once it is due to stop.
    fn left(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        deadline_update(&self.lock(), now, self.guest_budget, self.wall_ceiling)
    }

    /// What is left of the wall ceiling: no import may wait longer, since the call stops as the guest resumes.
    fn wall_left(&self, now: std::time::Instant) -> std::time::Duration {
        self.wall_ceiling
            .saturating_sub(now.saturating_duration_since(self.lock().started))
    }

    /// An import's `limit`, capped to end [`HOST_CALL_MARGIN`] before the wall ceiling: the guest resumes with time
    /// left to take the [`HOST_CALL_TIMEOUT`] error. Cut at the ceiling itself, the epoch check would stop the call
    /// as the error is lowered into the guest, and the guest would never see it. Zero once the margin is all
    /// that is left.
    fn cap(&self, limit: Duration, now: std::time::Instant) -> Duration {
        limit.min(self.wall_left(now).saturating_sub(HOST_CALL_MARGIN))
    }
}

/// The longest one host import of each kind may take. A database or a remote that is slow for everyone (live,
/// 2026-11-29: trivial reads at 1-1.5 s during a sync) gives the guest an error it can handle at this bound, instead
/// of the call running into the wall ceiling and trapping. The ceiling (`host_wait_allowance`) stays the bound on
/// the whole call.
const HOST_READ_LIMIT: Duration = Duration::from_secs(5);
/// See [`HOST_READ_LIMIT`]; writes touch more rows (`put-entry` makes ~8-12 round trips).
const HOST_WRITE_LIMIT: Duration = Duration::from_secs(10);
/// See [`HOST_READ_LIMIT`]; outbound requests, mail and model calls.
const HOST_NET_LIMIT: Duration = Duration::from_secs(30);

/// The error text a guest gets when a host import ran past its bound.
pub const HOST_CALL_TIMEOUT: &str = "host-call-timeout";

/// How long before a call's wall ceiling a capped import gives up (see [`CallTimer::cap`]).
const HOST_CALL_MARGIN: Duration = Duration::from_millis(500);

/// One import's bound: its kind's `nominal` limit, and the `limit` it gets in this call (capped near the ceiling).
#[derive(Debug, Clone, Copy)]
struct Bound {
    nominal: Duration,
    limit: Duration,
}

impl From<Duration> for Bound {
    fn from(limit: Duration) -> Self {
        Self {
            nominal: limit,
            limit,
        }
    }
}

/// A bound as the guest reads it: whole seconds, or milliseconds below one second or off the second.
fn bound_text(d: Duration) -> String {
    if d >= Duration::from_secs(1) && d.subsec_millis() == 0 {
        format!("{} s", d.as_secs())
    } else {
        format!("{} ms", d.as_millis())
    }
}

/// Runs one host import, giving up after its bound with [`HOST_CALL_TIMEOUT`] (an `Err` to the guest, not a trap).
/// The import's future is dropped at the bound: a database transaction in it rolls back, but a write whose commit
/// was already sent may still have been applied, which the message says. A zero bound (the call is at its ceiling's
/// margin) answers at once without starting the import.
async fn bounded<T>(
    import: &'static str,
    bound: impl Into<Bound>,
    call: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let Bound { nominal, limit } = bound.into();
    if limit.is_zero() {
        tracing::warn!(
            import,
            nominal_ms = nominal.as_millis(),
            "plugin host call not started: the call is out of time"
        );
        return Err(format!(
            "{HOST_CALL_TIMEOUT}: {import} not started, the call is out of time"
        ));
    }
    if let Ok(out) = tokio::time::timeout(limit, call).await {
        return out;
    }
    // A limit below the nominal one means the call was already near its ceiling, not that the import was slow.
    tracing::warn!(
        import,
        limit_ms = limit.as_millis(),
        nominal_ms = nominal.as_millis(),
        "plugin host call timed out"
    );
    Err(format!(
        "{HOST_CALL_TIMEOUT}: {import} took longer than {} (a write may or may not have been applied)",
        bound_text(limit)
    ))
}

/// What the epoch check does once a call's deadline comes: `None` interrupts it, `Some(d)` lets it run for `d`
/// more. Only the guest's own time counts toward `guest_budget`; time inside host calls (a database that is slow
/// for everyone) does not, up to `wall_ceiling` in all.
fn deadline_update(
    clock: &CallClock,
    now: std::time::Instant,
    guest_budget: std::time::Duration,
    wall_ceiling: std::time::Duration,
) -> Option<std::time::Duration> {
    let wall = now.saturating_duration_since(clock.started);
    let host = clock.in_host
        + clock.host_since.map_or(std::time::Duration::ZERO, |t| {
            now.saturating_duration_since(t)
        });
    let guest = wall.saturating_sub(host);
    if guest >= guest_budget || wall >= wall_ceiling {
        return None;
    }
    Some(
        guest_budget
            .saturating_sub(guest)
            .min(wall_ceiling.saturating_sub(wall)),
    )
}

/// Charges a call only for the guest's own time. The epoch deadline was wall clock, host calls included, and the
/// check fires as the guest resumes: on a slow database every `kv_get` or `put_entry` that took a while ended in an
/// `interrupt` trap in `cabi_realloc` (live, 2026-11-29), three of them switched the plugin off. A call hook now
/// times each host call, and when the deadline comes the call runs on for the guest time it has left.
fn charge_guest_time_only<T: 'static>(
    store: &mut WasmStore<T>,
    ticks: u64,
    budget: TaskBudget,
) -> CallTimer {
    let guest_budget = std::time::Duration::from_millis(EPOCH_TICK_MILLIS.saturating_mul(ticks));
    let timer = CallTimer::start(guest_budget, guest_budget + host_wait_allowance(budget));
    let hooked = timer.clone();
    store.call_hook(move |_, hook| {
        let mut c = hooked.lock();
        match hook {
            wasmtime::CallHook::CallingHost => {
                if c.depth == 0 {
                    c.host_since = Some(std::time::Instant::now());
                }
                c.depth = c.depth.saturating_add(1);
            }
            wasmtime::CallHook::ReturningFromHost => {
                c.depth = c.depth.saturating_sub(1);
                if c.depth == 0 {
                    if let Some(t) = c.host_since.take() {
                        c.in_host += t.elapsed();
                    }
                }
            }
            wasmtime::CallHook::CallingWasm | wasmtime::CallHook::ReturningFromWasm => {}
        }
        Ok(())
    });
    let checked = timer.clone();
    store.epoch_deadline_callback(move |_| {
        Ok(match checked.left(std::time::Instant::now()) {
            None => wasmtime::UpdateDeadline::Interrupt,
            Some(left) => wasmtime::UpdateDeadline::Continue(
                u64::try_from(left.as_millis() / u128::from(EPOCH_TICK_MILLIS))
                    .unwrap_or(u64::MAX)
                    .max(1),
            ),
        })
    });
    timer
}

/// Broker + pool accessor bundle shared across host calls.
pub struct HostEnv {
    /// The capability broker.
    pub broker: std::sync::Arc<crate::broker::Broker>,
    /// Destination pool.
    pub dest: sqlx::PgPool,
    /// Who is signed in, when this call serves one uncached request.
    ///
    /// `None` for boot-time calls, scheduled tasks, and — deliberately —
    /// page renders: those are cached and the result is shared, so a
    /// plugin personalising there would leak one visitor's page to the
    /// next. Only [`HostEnv::for_viewer`] sets it, and only the plugin
    /// route calls that.
    pub viewer: Option<Viewer>,
    /// How long the call may run.
    pub budget: TaskBudget,
}

impl HostEnv {
    /// An environment for work whose output is cached or serves nobody:
    /// boot, scheduled tasks, and every page render.
    #[must_use]
    pub fn background(broker: std::sync::Arc<crate::broker::Broker>, dest: sqlx::PgPool) -> Self {
        Self {
            broker,
            dest,
            viewer: None,
            budget: TaskBudget::Ordinary,
        }
    }

    /// The same environment, serving `viewer`.
    #[must_use]
    pub fn for_viewer(mut self, viewer: Option<Viewer>) -> Self {
        self.viewer = viewer;
        self
    }
}

impl HostCtx {
    /// The subject + destination bundle the data host functions take; its
    /// reads count on this call's own budget (ordinary or extended).
    fn data_ctx(&self) -> crate::hostdata::Ctx<'_> {
        crate::hostdata::Ctx {
            broker: &self.broker,
            pool: &self.dest,
            plugin_id: self.plugin_id,
            task: self.extended_budget(),
        }
    }

    /// Whether this call spends the extended-task quotas (its own counters)
    /// rather than the ordinary ones.
    fn extended_budget(&self) -> bool {
        self.budget == TaskBudget::Extended
    }

    /// An import's bound in this call: `limit`, capped to end [`HOST_CALL_MARGIN`] before the call's wall ceiling
    /// ([`CallTimer::cap`]), so the guest gets [`HOST_CALL_TIMEOUT`] with time to handle it instead of an
    /// `interrupt` trap as it resumes.
    fn bound(&self, limit: Duration) -> Bound {
        Bound {
            nominal: limit,
            limit: self
                .call_clock
                .as_ref()
                .map_or(limit, |t| t.cap(limit, std::time::Instant::now())),
        }
    }
}

impl wasmtime_wasi::WasiView for HostCtx {
    fn ctx(&mut self) -> wasmtime_wasi::WasiCtxView<'_> {
        wasmtime_wasi::WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// Options readable by plugins without extra grants.
const PUBLIC_OPTIONS: &[&str] = &[
    "site_title",
    "site_tagline",
    "permalink_pattern",
    "posts_per_page",
];

impl host::Host for HostCtx {
    async fn log(&mut self, level: host::LogLevel, message: String) {
        // `log:write` was declarable and never enforced, so the
        // capability told an operator nothing about what a plugin does.
        if self.broker.check_log(self.plugin_id).await != crate::broker::Decision::Allowed {
            return;
        }
        let target = format!("plugin:{}", self.plugin_name);
        match level {
            host::LogLevel::Trace => tracing::trace!(target, "{message}"),
            host::LogLevel::Debug => tracing::debug!(target, "{message}"),
            host::LogLevel::Info => tracing::info!(target, "{message}"),
            host::LogLevel::Warn => tracing::warn!(target, "{message}"),
            host::LogLevel::Error => tracing::error!(target, "{message}"),
        }
    }

    async fn get_post(&mut self, id: u64) -> Result<host::PostSummary, String> {
        bounded("get_post", self.bound(HOST_READ_LIMIT), async move {
            self.data_ctx()
                .allow_read(crate::capabilities::Capability::DbReadPosts)
                .await?;
            let Ok(Some(row)) = sqlx::query_as::<
                _,
                (
                    i64,
                    String,
                    String,
                    String,
                    String,
                    Option<chrono::DateTime<chrono::Utc>>,
                ),
            >(
                "SELECT id, type::text AS t, slug, title, COALESCE(excerpt,''), published_at \
                 FROM posts WHERE id = $1 AND status = 'published'",
            )
            .bind(i64::try_from(id).unwrap_or(-1))
            .fetch_optional(&self.dest)
            .await
            else {
                return Err(String::from("not found"));
            };
            let (rid, ptype, slug, title, excerpt, published) = row;
            Ok(host::PostSummary {
                id: u64::try_from(rid).unwrap_or(0),
                post_type: ptype,
                slug,
                title,
                excerpt,
                author_id: 0,
                published_at: published.map(|d| d.timestamp_millis().unsigned_abs()),
            })
        })
        .await
    }

    async fn query_posts(
        &mut self,
        filter_post_type: Option<String>,
        limit: u32,
    ) -> Result<Vec<host::PostSummary>, String> {
        bounded("query_posts", self.bound(HOST_READ_LIMIT), async move {
            self.data_ctx()
                .allow_read(crate::capabilities::Capability::DbReadPosts)
                .await?;
            let lim = i64::from(limit.clamp(1, 100));
            let rows = sqlx::query_as::<_, (i64, String, String, String, String)>(
                "SELECT id, type::text, slug, title, COALESCE(excerpt,'') FROM posts \
                 WHERE status = 'published' AND ($1::text IS NULL OR type::text = $1) \
                 ORDER BY published_at DESC NULLS LAST LIMIT $2",
            )
            .bind(filter_post_type)
            .bind(lim)
            .fetch_all(&self.dest)
            .await
            .map_err(|e| e.to_string())?;
            Ok(rows
                .into_iter()
                .map(|(id, ptype, slug, title, excerpt)| host::PostSummary {
                    id: u64::try_from(id).unwrap_or(0),
                    post_type: ptype,
                    slug,
                    title,
                    excerpt,
                    author_id: 0,
                    published_at: None,
                })
                .collect())
        })
        .await
    }

    async fn get_option(&mut self, key: String) -> Result<Option<String>, String> {
        bounded("get_option", self.bound(HOST_READ_LIMIT), async move {
            self.data_ctx()
                .allow_read(crate::capabilities::Capability::DbReadOptions)
                .await?;
            if !PUBLIC_OPTIONS.contains(&key.as_str()) {
                return Err(String::from("capability-denied"));
            }
            match sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT value FROM options WHERE key = $1",
            )
            .bind(&key)
            .fetch_optional(&self.dest)
            .await
            {
                Ok(Some(v)) => Ok(Some(
                    v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                )),
                _ => Ok(None),
            }
        })
        .await
    }

    async fn emit_event(&mut self, kind: host::EventKind, payload: String) -> Result<(), String> {
        if self.broker.check_event_emit(self.plugin_id).await != crate::broker::Decision::Allowed {
            return Err(String::from("capability-denied"));
        }
        if payload.len() > 64 * 1024 {
            return Err(String::from("payload too large"));
        }
        // A plugin may only announce things about content that exists,
        // and only by id: it cannot forge an event about arbitrary state.
        let id = serde_json::from_str::<serde_json::Value>(&payload)
            .ok()
            .and_then(|v| v.get("id").and_then(serde_json::Value::as_i64))
            .ok_or_else(|| String::from("payload must be an object with a numeric \"id\""))?;
        let event = match kind {
            host::EventKind::PostPublished => {
                vyasa_core::events::Event::Published(vyasa_core::events::PostPublished {
                    post_id: id,
                    author_id: 0,
                })
            }
            // Generic sandbox announcements cannot carry a verified prior
            // status, so `was_public` is always `false` and never read from
            // `payload`; cache subscribers check the loaded row instead of
            // trusting a plugin-supplied status or event kind.
            host::EventKind::PostUpdated => {
                vyasa_core::events::Event::Updated(vyasa_core::events::PostUpdated {
                    post_id: id,
                    was_public: false,
                    prior_public_path: None,
                    listing_changed: false,
                })
            }
            host::EventKind::PostTrashed => {
                vyasa_core::events::Event::Trashed(vyasa_core::events::PostTrashed {
                    post_id: id,
                    was_public: false,
                    prior_public_path: None,
                })
            }
            // A plugin cannot fabricate a comment or a render request:
            // those originate from a visitor, not from a plugin.
            host::EventKind::CommentAdded | host::EventKind::RequestRender => {
                return Err(String::from(
                    "this event kind cannot be emitted by a plugin",
                ));
            }
        };
        vyasa_core::events::emit(event);
        Ok(())
    }

    async fn fetch(&mut self, url: String) -> Result<String, String> {
        bounded("fetch", self.bound(HOST_NET_LIMIT), async move {
            // https only: `check_fetch` cannot parse anything else, and a
            // plaintext request from inside the sandbox is never what an
            // operator meant to grant.
            if !url.starts_with("https://") {
                return Err(String::from("only https:// URLs may be fetched"));
            }
            match self
                .broker
                .fetch_gate(self.plugin_id, &url, self.extended_budget())
                .await
            {
                crate::broker::Gate::Allowed => {}
                crate::broker::Gate::NotGranted => return Err(String::from("capability-denied")),
                crate::broker::Gate::OverQuota => {
                    return Err(String::from(crate::hostdata::QUOTA_EXCEEDED));
                }
            }
            let Some(fetch) = self.fetch.clone() else {
                return Err(String::from(
                    "outbound fetch is not configured on this site",
                ));
            };
            let body = fetch.get(&url).await?;
            // Charge the byte quota after the fact; an over-budget plugin
            // gets the body it already paid for and is refused next time.
            if !self
                .broker
                .record_bytes(self.plugin_id, body.len() as u64, self.extended_budget())
                .await
            {
                return Err(String::from(crate::hostdata::QUOTA_EXCEEDED));
            }
            Ok(body)
        })
        .await
    }

    async fn kv_get(&mut self, key: String) -> Result<Option<String>, String> {
        bounded("kv_get", self.bound(HOST_READ_LIMIT), async move {
            crate::hostdata::kv_get(&self.data_ctx(), key).await
        })
        .await
    }

    async fn kv_set(&mut self, key: String, value: String) -> Result<(), String> {
        bounded("kv_set", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::kv_set(&self.data_ctx(), key, value).await
        })
        .await
    }

    async fn kv_delete(&mut self, key: String) -> Result<(), String> {
        bounded("kv_delete", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::kv_delete(&self.data_ctx(), key).await
        })
        .await
    }

    async fn kv_list(&mut self, prefix: String, limit: u32) -> Result<Vec<String>, String> {
        bounded("kv_list", self.bound(HOST_READ_LIMIT), async move {
            crate::hostdata::kv_list(&self.data_ctx(), prefix, limit).await
        })
        .await
    }

    async fn list_comments(
        &mut self,
        post_id: u64,
        limit: u32,
    ) -> Result<Vec<host::CommentSummary>, String> {
        bounded("list_comments", self.bound(HOST_READ_LIMIT), async move {
            let rows = crate::hostdata::list_comments(&self.data_ctx(), post_id, limit).await?;
            Ok(rows
                .into_iter()
                .map(|c| host::CommentSummary {
                    id: c.id.unsigned_abs(),
                    post_id: c.post_id.unsigned_abs(),
                    author_name: c.author_name,
                    body_html: c.body_html,
                    created_at: c.created_at.unsigned_abs(),
                })
                .collect())
        })
        .await
    }

    async fn create_post(&mut self, input: host::NewPost) -> Result<u64, String> {
        bounded("create_post", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::create_post(
                &self.data_ctx(),
                crate::hostdata::NewPost {
                    post_type: input.post_type,
                    title: input.title,
                    slug: input.slug,
                    body_html: input.body_html,
                    excerpt: input.excerpt,
                    status: input.status,
                },
            )
            .await
        })
        .await
    }

    async fn update_post(&mut self, id: u64, patch: host::PostPatch) -> Result<(), String> {
        bounded("update_post", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::update_post(
                &self.data_ctx(),
                id,
                crate::hostdata::PostPatch {
                    title: patch.title,
                    body_html: patch.body_html,
                    excerpt: patch.excerpt,
                    status: patch.status,
                },
            )
            .await
        })
        .await
    }

    async fn current_viewer(&mut self) -> Result<Option<host::Viewer>, String> {
        bounded("current_viewer", self.bound(HOST_READ_LIMIT), async move {
            if self
                .broker
                .check_capability(self.plugin_id, &crate::capabilities::Capability::ViewerRead)
                .await
                != crate::broker::Decision::Allowed
            {
                return Err(String::from("capability-denied"));
            }
            Ok(self.viewer.as_ref().map(|v| host::Viewer {
                id: v.id.unsigned_abs(),
                display_name: v.display_name.clone(),
                role: v.role.clone(),
            }))
        })
        .await
    }

    async fn get_post_meta(&mut self, post_id: u64, key: String) -> Result<Option<String>, String> {
        bounded("get_post_meta", self.bound(HOST_READ_LIMIT), async move {
            crate::hostdata::get_post_meta(&self.data_ctx(), &self.plugin_name, post_id, key).await
        })
        .await
    }

    async fn set_post_meta(
        &mut self,
        post_id: u64,
        key: String,
        value: String,
    ) -> Result<(), String> {
        // One statement at the end, so a cut at the bound leaves nothing half-written.
        bounded("set_post_meta", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::set_post_meta(&self.data_ctx(), &self.plugin_name, post_id, key, value)
                .await
        })
        .await
    }

    async fn fetch_with(&mut self, req: host::FetchRequest) -> Result<host::FetchResponse, String> {
        bounded("fetch_with", self.bound(HOST_NET_LIMIT), async move {
            if !req.url.starts_with("https://") {
                return Err(String::from("only https:// URLs may be fetched"));
            }
            match self
                .broker
                .fetch_gate(self.plugin_id, &req.url, self.extended_budget())
                .await
            {
                crate::broker::Gate::Allowed => {}
                crate::broker::Gate::NotGranted => return Err(String::from("capability-denied")),
                crate::broker::Gate::OverQuota => {
                    return Err(String::from(crate::hostdata::QUOTA_EXCEEDED));
                }
            }
            let Some(fetch) = self.fetch.clone() else {
                return Err(String::from(
                    "outbound fetch is not configured on this site",
                ));
            };
            let reply = fetch.get_with(&req.url, req.headers).await?;
            if !self
                .broker
                .record_bytes(
                    self.plugin_id,
                    reply.body.len() as u64,
                    self.extended_budget(),
                )
                .await
            {
                return Err(String::from(crate::hostdata::QUOTA_EXCEEDED));
            }
            Ok(host::FetchResponse {
                status: reply.status,
                headers: reply.headers,
                body: reply.body,
            })
        })
        .await
    }

    // Not under `bounded`: `hostdata::put_entry`'s create path is several statements on their own connections
    // (the post, `plugin_posts`, SEO, the managed row). Cut between the first and the last, the post exists with
    // no managed row, and the guest's retry makes a second page at `<slug>-2` that no later sync updates or
    // prunes. Nothing cuts a slow one: each statement waits at most the pool's acquire timeout for a connection,
    // and the database sets no statement timeout, so it runs until it returns; the wall ceiling then stops the call.
    async fn put_entry(&mut self, input: host::EntryInput) -> Result<host::PutResult, String> {
        let out = crate::hostdata::put_entry(
            &self.data_ctx(),
            crate::hostdata::EntryInput {
                post_type: input.post_type,
                key: input.key,
                parent_key: input.parent_key,
                slug: input.slug,
                title: input.title,
                excerpt: input.excerpt,
                blocks_json: input.blocks_json,
                position: input.position,
                status: input.status,
                terms: input.terms,
                fields_json: input.fields_json,
                seo_json: input.seo_json,
                source_hash: input.source_hash,
                edit_url: input.edit_url,
            },
        )
        .await?;
        Ok(host::PutResult {
            id: out.id,
            outcome: out.outcome,
        })
    }

    async fn list_managed(&mut self, post_type: String) -> Result<Vec<host::ManagedEntry>, String> {
        bounded("list_managed", self.bound(HOST_READ_LIMIT), async move {
            Ok(crate::hostdata::list_managed(&self.data_ctx(), post_type)
                .await?
                .into_iter()
                .map(|e| host::ManagedEntry {
                    key: e.key,
                    id: e.id,
                    source_hash: e.source_hash,
                })
                .collect())
        })
        .await
    }

    async fn delete_entry(&mut self, key: String) -> Result<(), String> {
        bounded("delete_entry", self.bound(HOST_WRITE_LIMIT), async move {
            crate::hostdata::delete_entry(&self.data_ctx(), key).await
        })
        .await
    }

    async fn now_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    async fn call_budget_ms(&mut self) -> u32 {
        self.call_clock
            .as_ref()
            .and_then(|t| t.left(std::time::Instant::now()))
            .map_or(0, |left| {
                u32::try_from(left.as_millis()).unwrap_or(u32::MAX)
            })
    }

    async fn send_mail(&mut self, to: String, subject: String, body: String) -> Result<(), String> {
        bounded("send_mail", self.bound(HOST_NET_LIMIT), async move {
            crate::hostdata::send_mail(&self.data_ctx(), &self.plugin_name, to, subject, body).await
        })
        .await
    }

    async fn ai_complete(&mut self, system: String, user: String) -> Result<String, String> {
        bounded("ai_complete", self.bound(HOST_NET_LIMIT), async move {
            // Refusals that need no grant come first, so they spend no quota.
            if self.ai_window == AiWindow::Forbidden {
                return Err(String::from(
                    "ai-complete is not available in the page-html filter",
                ));
            }
            if user.chars().count() > MAX_AI_PROMPT_CHARS {
                return Err(String::from("prompt too long"));
            }
            if system.chars().count() > MAX_AI_SYSTEM_CHARS {
                return Err(String::from("system prompt too long"));
            }
            match self
                .broker
                .ai_gate(self.plugin_id, self.extended_budget())
                .await
            {
                crate::broker::Gate::Allowed => {}
                crate::broker::Gate::NotGranted => return Err(String::from("capability-denied")),
                crate::broker::Gate::OverQuota => {
                    return Err(String::from(crate::hostdata::QUOTA_EXCEEDED));
                }
            }
            let Some(ai) = self.ai.clone() else {
                return Err(String::from("no text model is set up on this site"));
            };
            let reply = ai.complete(&self.plugin_name, system, user);
            match self.ai_window {
                AiWindow::Render => tokio::time::timeout(RENDER_AI_TIMEOUT, reply)
                    .await
                    .unwrap_or_else(|_| Err(String::from("ai-complete timed out"))),
                _ => reply.await,
            }
        })
        .await
    }
}

/// One pooled plugin: instance + its store behind a mutex.
pub struct PooledPlugin {
    /// Component linked against the host imports, ready to instantiate.
    ///
    /// Deliberately *not* a live instance: every call gets its own store
    /// and instance. Sharing one instance behind a mutex made a plugin a
    /// site-wide serialization point (eight concurrent renders through a
    /// 670 ms plugin took 5 seconds instead of 700 ms) and let a plugin's
    /// globals persist from one visitor's request into the next.
    pub pre: VyasaPluginPre<HostCtx>,
    /// Plugin name, for host-side logging and audit.
    pub name: String,
    /// Whether the component also implements the superset world.
    ///
    /// Resolved once, at load: asking per call would pay an export lookup
    /// on every request for an answer that cannot change while the
    /// component is cached.
    pub v2: bool,
}

/// Instance pool keyed by (plugin_id, version).
#[allow(missing_docs)]
pub type InstancePool = HashMap<i64, Arc<PooledPlugin>>;

/// The execution substrate.
#[derive(Clone)]
pub struct WasmtimeHost {
    engine: Engine,
    linker: Arc<Linker<HostCtx>>,
    repo: PluginsRepo,
    instances: Arc<tokio::sync::Mutex<InstancePool>>,
    limits: HostLimits,
    ai: Arc<std::sync::RwLock<Option<Arc<dyn AiBackend>>>>,
    fetch: Arc<std::sync::RwLock<Option<Arc<dyn FetchBackend>>>>,
    /// Recent resource traps (epoch deadline, fuel) per plugin; see [`TrapStrikes`].
    strikes: Arc<std::sync::Mutex<HashMap<i64, TrapStrikes>>>,
    /// When a resource trap last marked each plugin `degraded`. The reload after the eviction keeps that mark
    /// (instead of writing `loaded` over it) until `strike_window` has passed without another one; the first call
    /// after that writes `loaded` (see [`WasmtimeHost::clear_expired_degrade`]). [`WasmtimeHost::evict`] forgets it.
    degraded_at: Arc<std::sync::Mutex<HashMap<i64, std::time::Instant>>>,
    /// How long resource traps count as strikes and a `degraded` mark is kept: [`STRIKE_WINDOW`] unless a test set
    /// a shorter one with [`WasmtimeHost::with_strike_window`].
    strike_window: Duration,
    /// Plugins `load` refused (disabled or errored), with when the refusal was read and logged; see [`REFUSAL_TTL`].
    refused: Arc<std::sync::Mutex<HashMap<i64, (std::time::Instant, String)>>>,
    /// The compiled component of each plugin, keyed by plugin id with the sha-256 of the artifact it was compiled
    /// from. An eviction (a settings save, a trap, the admin's settings-form re-read after a slow call) drops the
    /// linked instance only; the reload links this again instead of compiling the same bytes. Compiling the docs
    /// plugin's 1.2 MB component allocated about 10 MiB that the allocator kept, so every eviction grew the
    /// process: a docs site with a 512 MiB limit was OOM-killed that way.
    compiled: Arc<std::sync::Mutex<HashMap<i64, (String, Component)>>>,
    /// Components compiled since start (kept ones reused do not count): what the tests read.
    compiles: Arc<std::sync::atomic::AtomicUsize>,
}

/// Most compiled components [`WasmtimeHost`] keeps, as for its instance pool.
const MAX_COMPILED: usize = 64;

/// How long `load` answers a refused plugin from memory before it reads the plugins table again. An errored plugin
/// keeps its sections registered until a restart, so without this every section of every page ran a full `plugins`
/// `SELECT` and failed with nothing in the log. [`WasmtimeHost::evict`] (enable, disable, install) clears it at once.
const REFUSAL_TTL: Duration = Duration::from_secs(60);

/// Resource traps within this window count against one plugin.
const STRIKE_WINDOW: Duration = Duration::from_secs(600);
/// Resource traps within [`STRIKE_WINDOW`] that disable a plugin. One or two are a slow minute, not a broken plugin.
const STRIKE_LIMIT: usize = 3;

/// The recent resource traps of one plugin.
///
/// The epoch deadline is wall-clock time and a guest parked on a host call is only interrupted once the call returns,
/// so a busy server (a deploy uploading a theme and publishing pages while a docs sync runs) can trap a healthy plugin
/// once. Disabling it for good on that one trap turned a slow minute into an outage that only an administrator could
/// end. A plugin that keeps trapping is still disabled.
#[derive(Debug, Default)]
struct TrapStrikes(Vec<std::time::Instant>);

impl TrapStrikes {
    /// Records a trap at `now`; the number of traps inside `window`, this one included.
    fn record(&mut self, now: std::time::Instant, window: Duration) -> usize {
        self.0.retain(|t| now.duration_since(*t) < window);
        self.0.push(now);
        self.0.len()
    }
}

/// Which kind of call trapped, for [`WasmtimeHost::on_trap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrapPath {
    /// A call the site depends on (a hook, a task, a declaration at load): resource traps count as strikes.
    Call,
    /// A re-read the admin makes of a declaration it already holds: a resource trap only evicts; the caller keeps
    /// the answer from load.
    Refresh,
    /// Rendering part of a page for a reader (a filter point such as a plugin section, or a plugin block): a
    /// resource trap evicts and marks the plugin degraded, and is not a strike. A render has the ordinary 2 s
    /// ceiling, so a busy database or a burst of page views makes a few renders slow without anything being wrong;
    /// counting them disabled the plugin for the whole site. The page shows the section as unresolved meanwhile,
    /// and the plugins page keeps `degraded` with the reason through the reload, until [`STRIKE_WINDOW`] passes
    /// without another such trap.
    Render,
}

/// True for a trap that says the call was too slow or too hungry, not that the plugin's code is broken: the epoch
/// deadline (`Interrupt`) and fuel exhaustion.
fn is_resource_trap(err: &wasmtime::Error) -> bool {
    matches!(
        err.downcast_ref::<wasmtime::Trap>(),
        Some(wasmtime::Trap::Interrupt | wasmtime::Trap::OutOfFuel)
    )
}

impl WasmtimeHost {
    /// Wires the text model plugins may call through `ai-complete`.
    pub fn set_ai_backend(&self, backend: Arc<dyn AiBackend>) {
        if let Ok(mut slot) = self.ai.write() {
            *slot = Some(backend);
        }
    }

    /// Wires outbound HTTP for `fetch`. Without it the capability exists
    /// but every call is refused, which is how it shipped.
    pub fn set_fetch_backend(&self, backend: Arc<dyn FetchBackend>) {
        if let Ok(mut slot) = self.fetch.write() {
            *slot = Some(backend);
        }
    }

    /// Builds an engine with epoch interruption enabled and spawns the
    /// ticker advancing deadlines.
    ///
    /// # Errors
    /// [`AppError::Internal`] when the engine cannot be configured.
    pub fn new(repo: PluginsRepo) -> Result<Self, AppError> {
        Self::with_limits(repo, HostLimits::default())
    }

    /// Same as [`WasmtimeHost::new`] with explicit limits.
    ///
    /// # Errors
    /// See [`WasmtimeHost::new`].
    pub fn with_limits(repo: PluginsRepo, limits: HostLimits) -> Result<Self, AppError> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config)
            .map_err(|e| AppError::internal_msg(format!("wasmtime engine: {e}")))?;

        // Advance epochs every 50 ms so deadline checks fire promptly.
        let ticker = engine.clone();
        tokio::spawn(async move {
            let mut tick =
                tokio::time::interval(std::time::Duration::from_millis(EPOCH_TICK_MILLIS));
            loop {
                tick.tick().await;
                ticker.increment_epoch();
            }
        });

        let mut linker: Linker<HostCtx> = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async::<HostCtx>(&mut linker)
            .map_err(|e| AppError::internal_msg(format!("wasi linker: {e}")))?;
        VyasaPlugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |ctx| ctx)
            .map_err(|e| AppError::internal_msg(format!("linker: {e}")))?;

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            repo,
            instances: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            limits,
            ai: Arc::new(std::sync::RwLock::new(None)),
            fetch: Arc::new(std::sync::RwLock::new(None)),
            strikes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            degraded_at: Arc::new(std::sync::Mutex::new(HashMap::new())),
            strike_window: STRIKE_WINDOW,
            refused: Arc::new(std::sync::Mutex::new(HashMap::new())),
            compiled: Arc::new(std::sync::Mutex::new(HashMap::new())),
            compiles: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    /// Loads (or returns the pooled) instance for the plugin's active
    /// version. Disabled/errored plugins are refused; artifact hashes are
    /// verified before compile.
    ///
    /// # Errors
    /// [`AppError::NotFound`] for unknown plugins; hash mismatch is
    /// [`AppError::validation`]; compile/instantiate failures mark the
    /// plugin errored and surface as internal errors.
    pub async fn load(&self, plugin_id: i64, env: &HostEnv) -> Result<Arc<PooledPlugin>, AppError> {
        // Cache hit is the hot path: a page render calls every registered
        // plugin, and this used to `SELECT` the whole plugins table each
        // time before doing anything else. Enable/disable and version
        // changes take effect at the next boot (that is already true of
        // hook registration), and a trap evicts the entry here and now,
        // so a stale entry cannot keep a broken plugin running.
        if let Some(hit) = self.instances.lock().await.get(&plugin_id) {
            return Ok(Arc::clone(hit));
        }
        if let Some(name) = self.recent_refusal(plugin_id) {
            return Err(Self::refusal(&name));
        }
        let row: PluginRow = self
            .repo
            .list()
            .await?
            .into_iter()
            .find(|p| p.id == plugin_id)
            .ok_or_else(|| AppError::not_found("plugin", plugin_id))?;
        if !row.enabled || row.status == "errored" {
            self.remember_refusal(plugin_id, &row.name, &row.status);
            return Err(Self::refusal(&row.name));
        }
        let inst = self.instantiate(&row, env).await?;
        let mut pool = self.instances.lock().await;
        // A linked component is cheap to hold (no instance, no store), so
        // the bound only guards against an unbounded install list.
        if pool.len() >= 64 && !pool.contains_key(&plugin_id) {
            if let Some(victim) = pool.keys().copied().next() {
                drop(pool.remove(&victim));
            }
        }
        pool.insert(plugin_id, Arc::clone(&inst));
        drop(pool);
        if !self.recently_degraded(plugin_id) {
            self.repo.set_status(plugin_id, "loaded").await.ok();
        }
        Ok(inst)
    }

    /// Drops a cached component so the next call reloads it from the
    /// database. Call after install, enable, disable or rollback.
    ///
    /// It also forgets a resource trap's `degraded` mark: what earned it belonged to the instance being replaced, so
    /// the reload writes `loaded` (an upgrade inside the window used to keep the old version's reason).
    pub async fn evict(&self, plugin_id: i64) {
        self.drop_cached(plugin_id).await;
        self.degraded_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&plugin_id);
    }

    /// Forgets the plugin entirely: [`WasmtimeHost::evict`], and its compiled component too. For an uninstall: a
    /// reinstall gets a new id, so an entry kept under the old one would never be read again and would hold its
    /// compiled code until [`MAX_COMPILED`] other plugins pushed it out. A disabled or errored plugin keeps its
    /// compile (one per id, and turning it back on is then cheap).
    pub async fn forget(&self, plugin_id: i64) {
        self.evict(plugin_id).await;
        self.compiled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&plugin_id);
    }

    /// Drops the cached component and refusal, keeping a `degraded` mark: what a trap does to start the next call
    /// clean.
    async fn drop_cached(&self, plugin_id: i64) {
        self.instances.lock().await.remove(&plugin_id);
        self.refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&plugin_id);
    }

    /// The same host with resource traps counted, and `degraded` marks kept, over `window` instead of
    /// [`STRIKE_WINDOW`]. For tests that need the window to pass.
    #[must_use]
    pub fn with_strike_window(mut self, window: Duration) -> Self {
        self.strike_window = window;
        self
    }

    /// Moves the plugin's `degraded` mark `by` into the past, as if that much time had passed since the trap;
    /// `false` when there is no mark (or the clock cannot go back that far). For tests that need the strike window
    /// to pass without sleeping through it, so a slow machine cannot run out of the window by accident. Built only
    /// for tests (the crate's own and, through the `testing` feature, its integration tests), never in a release.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn backdate_degrade_mark(&self, plugin_id: i64, by: Duration) -> bool {
        let mut all = self
            .degraded_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(at) = all.get_mut(&plugin_id) else {
            return false;
        };
        match at.checked_sub(by) {
            Some(earlier) => {
                *at = earlier;
                true
            }
            None => false,
        }
    }

    fn refusal(name: &str) -> AppError {
        AppError::validation(format!("plugin {name} is disabled or errored"))
    }

    /// The plugin's name if `load` refused it less than [`REFUSAL_TTL`] ago.
    fn recent_refusal(&self, plugin_id: i64) -> Option<String> {
        let refused = self
            .refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        refused
            .get(&plugin_id)
            .filter(|(at, _)| at.elapsed() < REFUSAL_TTL)
            .map(|(_, name)| name.clone())
    }

    /// Remembers a refusal and logs it: once per plugin per [`REFUSAL_TTL`], however many sections ask.
    fn remember_refusal(&self, plugin_id: i64, name: &str, status: &str) {
        tracing::warn!(
            plugin_id,
            plugin = name,
            status,
            "plugin is disabled or errored: its sections, blocks and filters render nothing until it is enabled again"
        );
        self.refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(plugin_id, (std::time::Instant::now(), name.to_owned()));
    }

    /// Whether a compiled component for the plugin is held in the pool.
    pub async fn is_loaded(&self, plugin_id: i64) -> bool {
        self.instances.lock().await.contains_key(&plugin_id)
    }

    /// Compiles and links the component. No instance is created here:
    /// instances are per call.
    async fn instantiate(
        &self,
        row: &PluginRow,
        _env: &HostEnv,
    ) -> Result<Arc<PooledPlugin>, AppError> {
        let (bytes, sha) = self.repo.wasm_bytes(row.id, &row.version).await?;
        if sha256_hex(&bytes) != sha {
            self.repo.set_status(row.id, "errored").await.ok();
            self.repo
                .set_status_reason(
                    row.id,
                    "errored",
                    "the stored artifact does not match its hash",
                )
                .await
                .ok();
            return Err(AppError::validation(format!(
                "plugin {} artifact hash mismatch",
                row.name
            )));
        }
        let component = match self.compile(row.id, &sha, &bytes) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("component {}: compile failed: {e}", row.name);
                self.mark_errored(row.id).await;
                self.repo
                    .set_status_reason(row.id, "errored", &msg)
                    .await
                    .ok();
                return Err(AppError::internal_msg(msg));
            }
        };
        let pre = match self
            .linker
            .instantiate_pre(&component)
            .and_then(VyasaPluginPre::new)
        {
            Ok(pre) => pre,
            Err(e) => {
                let msg = format!("link {}: {e}", row.name);
                self.mark_errored(row.id).await;
                self.repo
                    .set_status_reason(row.id, "errored", &msg)
                    .await
                    .ok();
                return Err(AppError::internal_msg(msg));
            }
        };
        // A base-world plugin fails this and is served by the v1 path;
        // nothing about that is an error, so it is not logged as one.
        let v2 = v2::VyasaPluginV2Pre::new(pre.instance_pre().clone()).is_ok();
        tracing::debug!(plugin = %row.name, v2, "plugin linked");
        Ok(Arc::new(PooledPlugin {
            pre,
            name: row.name.clone(),
            v2,
        }))
    }

    /// The compiled component of `bytes` (whose sha-256 is `sha`) for `plugin_id`: the one kept from an earlier
    /// load of the same artifact, or a new compile, kept for the next load.
    fn compile(&self, plugin_id: i64, sha: &str, bytes: &[u8]) -> wasmtime::Result<Component> {
        let lock = || {
            self.compiled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some((kept_sha, c)) = lock().get(&plugin_id) {
            if kept_sha == sha {
                return Ok(c.clone());
            }
        }
        let component = Component::from_binary(&self.engine, bytes)?;
        self.compiles
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Which plugins have a linked instance now: those are the ones in use, so the cap drops another first.
        // `try_lock`: this runs outside the async lock's holders; when it is busy, any entry may go.
        let linked: Vec<i64> = self
            .instances
            .try_lock()
            .map(|pool| pool.keys().copied().collect())
            .unwrap_or_default();
        let mut kept = lock();
        if kept.len() >= MAX_COMPILED && !kept.contains_key(&plugin_id) {
            let victim = kept
                .keys()
                .copied()
                .find(|id| !linked.contains(id))
                .or_else(|| kept.keys().copied().next());
            if let Some(victim) = victim {
                kept.remove(&victim);
            }
        }
        kept.insert(plugin_id, (sha.to_owned(), component.clone()));
        Ok(component)
    }

    /// Whether a compiled component is kept for `plugin_id`. For tests.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    #[must_use]
    pub fn has_compiled(&self, plugin_id: i64) -> bool {
        self.compiled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&plugin_id)
    }

    /// How many components this host has compiled (a kept one reused does not count). For tests.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    #[must_use]
    pub fn compile_count(&self) -> usize {
        self.compiles.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A store for one call: fresh guest state, fresh fuel, its own
    /// deadline. Creating one per call is what makes plugin calls
    /// concurrent and keeps one request's guest state out of the next.
    fn call_store(
        &self,
        pooled: &PooledPlugin,
        plugin_id: i64,
        env: &HostEnv,
    ) -> WasmStore<HostCtx> {
        let limits = Some(
            wasmtime::StoreLimitsBuilder::new()
                .memory_size(self.limits.max_memory_bytes)
                .build(),
        );
        let (fuel, ticks) = self.limits.for_budget(env.budget);
        let mut store = WasmStore::new(
            &self.engine,
            HostCtx {
                plugin_name: pooled.name.clone(),
                plugin_id,
                limits,
                wasi: wasmtime_wasi::WasiCtxBuilder::new().build(),
                table: wasmtime_wasi::ResourceTable::new(),
                broker: env.broker.clone(),
                dest: env.dest.clone(),
                ai: self.ai.read().ok().and_then(|g| g.clone()),
                fetch: self.fetch.read().ok().and_then(|g| g.clone()),
                viewer: env.viewer.clone(),
                ai_window: AiWindow::Unbounded,
                call_clock: None,
                budget: env.budget,
            },
        );
        // Both budgets are best-effort: a store that refuses them still
        // runs, just unbounded, which the epoch ticker still interrupts.
        let _ = store.set_fuel(fuel);
        store.limiter(|ctx: &mut HostCtx| {
            ctx.limits
                .as_mut()
                .unwrap_or_else(|| unreachable!("limits set at instantiation"))
        });
        store.set_epoch_deadline(ticks);
        let timer = charge_guest_time_only(&mut store, ticks, env.budget);
        store.data_mut().call_clock = Some(timer);
        store
    }

    /// Instantiates for one call: the raw instance plus its store.
    ///
    /// Kept separate from the binding construction so that a v2 call binds
    /// the *same* instance through the superset world rather than paying
    /// for a second instantiation.
    async fn begin(
        &self,
        plugin_id: i64,
        env: &HostEnv,
    ) -> Result<
        (
            Arc<PooledPlugin>,
            wasmtime::component::Instance,
            WasmStore<HostCtx>,
        ),
        AppError,
    > {
        let pooled = self.load(plugin_id, env).await?;
        self.clear_expired_degrade(plugin_id).await;
        let mut store = self.call_store(&pooled, plugin_id, env);
        let instance = pooled
            .pre
            .instance_pre()
            .instantiate_async(&mut store)
            .await
            .map_err(|e| AppError::internal_msg(format!("instantiate: {e}")))?;
        Ok((pooled, instance, store))
    }

    /// Instantiates for one call and hands back the bindings plus store.
    async fn begin_call(
        &self,
        plugin_id: i64,
        env: &HostEnv,
    ) -> Result<(VyasaPlugin, WasmStore<HostCtx>), AppError> {
        let (_, instance, mut store) = self.begin(plugin_id, env).await?;
        let bindings = VyasaPlugin::new(&mut store, &instance)
            .map_err(|e| AppError::internal_msg(format!("bind: {e}")))?;
        Ok((bindings, store))
    }

    /// The same, through the superset world.
    ///
    /// `Ok(None)` means the plugin implements the base world only — an
    /// ordinary answer, not a failure: it is how a plugin built before v2
    /// existed keeps working.
    async fn begin_call_v2(
        &self,
        plugin_id: i64,
        env: &HostEnv,
    ) -> Result<Option<(v2::VyasaPluginV2, WasmStore<HostCtx>)>, AppError> {
        let (pooled, instance, mut store) = self.begin(plugin_id, env).await?;
        if !pooled.v2 {
            return Ok(None);
        }
        let bindings = v2::VyasaPluginV2::new(&mut store, &instance)
            .map_err(|e| AppError::internal_msg(format!("bind v2: {e}")))?;
        Ok(Some((bindings, store)))
    }

    /// Whether this plugin implements the superset world.
    ///
    /// # Errors
    /// Propagates load failures.
    pub async fn supports_v2(&self, plugin_id: i64, env: &HostEnv) -> Result<bool, AppError> {
        Ok(self.load(plugin_id, env).await?.v2)
    }

    /// Calls the plugin's `init` export with admin config.
    ///
    /// Returns `Err(msg)` when the plugin itself rejected the config and
    /// [`AppError::internal`] on traps (which also mark the plugin errored).
    ///
    /// # Errors
    /// Propagates load failures.
    pub async fn call_init(
        &self,
        plugin_id: i64,
        config_json: &str,
        env: &HostEnv,
    ) -> Result<Result<(), String>, AppError> {
        let (bindings, mut store) = self.begin_call(plugin_id, env).await?;
        match bindings.call_init(&mut store, config_json).await {
            Ok(result) => Ok(result.map(|_| ())),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.mark_errored(plugin_id).await;
                self.repo
                    .set_status_reason(plugin_id, "errored", &format!("init trapped: {msg}"))
                    .await
                    .ok();
                Err(AppError::internal_msg(format!("init trap: {msg}")))
            }
        }
    }

    /// Invokes the `filter` export with fuel/epoch enforcement.
    ///
    /// Traps never propagate: they mark the plugin errored+disabled and
    /// return [`InvokeOutcome::Failed`] so request handling proceeds.
    pub async fn invoke_filter(
        &self,
        plugin_id: i64,
        stage: FilterStage,
        content: String,
        env: &HostEnv,
    ) -> InvokeOutcome {
        let page_html = matches!(stage, FilterStage::PageHtml);
        // `page-html` rewrites every public page, script included, so it
        // is a granted power rather than something every installed plugin
        // gets. Registration is shared with the post-trashed action, so
        // the gate lives here; a plugin without the grant is skipped, not
        // degraded — not asking for a power is not a failure.
        if page_html
            && !env
                .broker
                .holds(plugin_id, &crate::capabilities::Capability::HtmlPage)
                .await
        {
            return InvokeOutcome::Ok(content);
        }
        let (bindings, mut store) = match self.begin_call(plugin_id, env).await {
            Ok(pair) => pair,
            Err(e) => return InvokeOutcome::Failed(e.to_string()),
        };
        store.data_mut().ai_window = if page_html {
            AiWindow::Forbidden
        } else {
            AiWindow::Render
        };
        match bindings.call_filter(&mut store, stage, &content).await {
            Ok(out) => InvokeOutcome::Ok(out),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Call).await;
                InvokeOutcome::Failed(msg)
            }
        }
    }

    /// True while a resource trap's `degraded` mark is younger than the strike window; forgets older ones.
    fn recently_degraded(&self, plugin_id: i64) -> bool {
        self.degrade_state(plugin_id) == Some(true)
    }

    /// `Some(true)` while the plugin's `degraded` mark is inside the strike window, `Some(false)` once for a mark
    /// that has just expired (which it forgets), `None` without one.
    fn degrade_state(&self, plugin_id: i64) -> Option<bool> {
        let mut all = self
            .degraded_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = *all.get(&plugin_id)?;
        if at.elapsed() < self.strike_window {
            return Some(true);
        }
        all.remove(&plugin_id);
        Some(false)
    }

    /// Writes `loaded` over a `degraded` mark once the strike window has passed without another trap. A degraded
    /// plugin reloaded inside the window stays cached, so `load` never runs again to do this; every call does it
    /// here instead, at the cost of one mutex lookup (a database write only the first time after the window).
    async fn clear_expired_degrade(&self, plugin_id: i64) {
        if self.degrade_state(plugin_id) == Some(false) {
            // Only over the `degraded` it clears: a trap or an error written since then stays.
            self.repo
                .set_status_from(plugin_id, "degraded", "loaded")
                .await
                .ok();
        }
    }

    /// Evicts the plugin and marks it `degraded` with `reason`, a mark the reload keeps for the strike window.
    async fn degrade(&self, plugin_id: i64, reason: &str) {
        self.drop_cached(plugin_id).await;
        self.degraded_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(plugin_id, std::time::Instant::now());
        self.repo.mark_degraded(plugin_id, reason).await.ok();
    }

    async fn mark_errored(&self, plugin_id: i64) {
        // Evict first: the cached component must not answer another call
        // now that the plugin is disabled.
        self.evict(plugin_id).await;
        self.degraded_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&plugin_id);
        self.repo.set_status(plugin_id, "errored").await.ok();
        self.repo.set_enabled(plugin_id, false).await.ok();
    }

    async fn on_trap(&self, plugin_id: i64, trap: &wasmtime::Error, message: &str, path: TrapPath) {
        tracing::warn!(plugin_id, "plugin trap: {message}");
        let reason = format!("trapped: {message}");
        if is_resource_trap(trap) && path == TrapPath::Refresh {
            // A re-read of a declaration (the admin polls a settings form once a minute) must not be what disables a
            // plugin on a busy server: evict so the next call starts clean, and leave the strikes and status alone.
            self.drop_cached(plugin_id).await;
            return;
        }
        if is_resource_trap(trap) && path == TrapPath::Render {
            // A slow render of one page must not switch the plugin off for every page: evict so the next call
            // starts clean, and say so on the plugins page, without a strike.
            self.degrade(
                plugin_id,
                &format!("{reason} (a page render; the plugin stays on)"),
            )
            .await;
            return;
        }
        if is_resource_trap(trap) {
            let strikes = {
                let mut all = self
                    .strikes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                all.entry(plugin_id)
                    .or_default()
                    .record(std::time::Instant::now(), self.strike_window)
            };
            if strikes < STRIKE_LIMIT {
                // Evict so the next call starts clean; the plugin stays enabled.
                let reason =
                    format!("{reason} (call {strikes} of {STRIKE_LIMIT} allowed in ten minutes)");
                self.degrade(plugin_id, &reason).await;
                return;
            }
        }
        self.mark_errored(plugin_id).await;
        // The cause on the plugins page: `mark_errored` alone left the reason empty.
        self.repo
            .set_status_reason(plugin_id, "errored", &reason)
            .await
            .ok();
    }

    /// A trap's real reason.
    ///
    /// `Display` on a wasmtime error prints only the backtrace, so a
    /// production trap logged as "error while executing at wasm
    /// backtrace" with no cause — which is unactionable. Fuel
    /// exhaustion, an epoch deadline and an explicit unreachable all
    /// live in the source chain.
    fn trap_reason(err: &wasmtime::Error) -> String {
        // `{:#}` on a wasmtime error renders the whole cause chain,
        // which is where "all fuel consumed" and "epoch deadline" live.
        // The trap's kind goes first: the backtrace after it is long, and the plugins page keeps only the first 500
        // characters, which cut "(trap: interrupt)" off the end and left a slow host call looking like a memory fault.
        let chain = format!("{err:#}");
        match err.downcast_ref::<wasmtime::Trap>() {
            Some(trap) => format!("{trap}: {chain}"),
            None => chain,
        }
    }
}

#[cfg(test)]
mod refresh_trap_tests {
    use super::STRIKE_LIMIT;
    use vyasa_db::repo::PluginsRepo;
    use vyasa_testkit::TestDb;

    use super::{TrapPath, WasmtimeHost};

    fn trap(t: wasmtime::Trap) -> wasmtime::Error {
        wasmtime::Error::new(t)
    }

    #[tokio::test]
    async fn resource_traps_on_the_refresh_path_leave_the_plugin_enabled_and_unstruck() {
        let db = TestDb::new().await;
        let repo = PluginsRepo::new(db.pool().clone());
        let row = crate::lifecycle::install(
            &repo,
            "poller",
            "1.0.0",
            b"\0asm",
            "aaa",
            &serde_json::json!([]),
        )
        .await
        .expect("install");
        // A new plugin starts disabled; enable it so the assertions below
        // test the trap handling and not the install default.
        repo.set_enabled(row.id, true).await.expect("enable");
        repo.set_status(row.id, "loaded").await.expect("status");
        let host = WasmtimeHost::new(repo.clone()).expect("engine");
        for t in [
            wasmtime::Trap::Interrupt,
            wasmtime::Trap::OutOfFuel,
            wasmtime::Trap::Interrupt,
        ] {
            host.on_trap(row.id, &trap(t), "register-admin: slow", TrapPath::Refresh)
                .await;
        }
        let now = repo
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|p| p.id == row.id)
            .expect("row");
        assert!(
            now.enabled,
            "three refresh traps must not disable the plugin"
        );
        assert_eq!(now.status, "loaded", "nor change its status");
        assert!(
            host.strikes.lock().expect("strikes").get(&row.id).is_none(),
            "nor record a strike"
        );
        // The same three on an ordinary call still disable it.
        for t in [
            wasmtime::Trap::Interrupt,
            wasmtime::Trap::OutOfFuel,
            wasmtime::Trap::Interrupt,
        ] {
            host.on_trap(row.id, &trap(t), "hook: slow", TrapPath::Call)
                .await;
        }
        let now = repo
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|p| p.id == row.id)
            .expect("row");
        assert!(!now.enabled);
        assert_eq!(now.status, "errored");
    }

    #[tokio::test]
    async fn slow_page_renders_never_disable_the_plugin_and_say_so() {
        let db = TestDb::new().await;
        let repo = PluginsRepo::new(db.pool().clone());
        let row = crate::lifecycle::install(
            &repo,
            "sections",
            "1.0.0",
            b"\0asm",
            "aaa",
            &serde_json::json!([]),
        )
        .await
        .expect("install");
        repo.set_enabled(row.id, true).await.expect("enable");
        repo.set_status(row.id, "loaded").await.expect("status");
        let host = WasmtimeHost::new(repo.clone()).expect("engine");
        for _ in 0..(STRIKE_LIMIT + 2) {
            host.on_trap(
                row.id,
                &trap(wasmtime::Trap::Interrupt),
                "filter-at render-section: slow",
                TrapPath::Render,
            )
            .await;
        }
        let now = repo
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|p| p.id == row.id)
            .expect("row");
        assert!(now.enabled, "slow renders must not disable the plugin");
        assert_eq!(now.status, "degraded");
        assert!(
            now.status_reason.contains("a page render"),
            "{}",
            now.status_reason
        );
        assert!(
            host.strikes.lock().expect("strikes").get(&row.id).is_none(),
            "nor record a strike"
        );
        // A code trap in a render is still a broken plugin.
        host.on_trap(
            row.id,
            &trap(wasmtime::Trap::UnreachableCodeReached),
            "filter-at render-section",
            TrapPath::Render,
        )
        .await;
        let now = repo
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|p| p.id == row.id)
            .expect("row");
        assert!(!now.enabled);
        assert_eq!(now.status, "errored");
    }

    #[tokio::test]
    async fn a_code_trap_on_the_refresh_path_still_disables_the_plugin() {
        let db = TestDb::new().await;
        let repo = PluginsRepo::new(db.pool().clone());
        let row = crate::lifecycle::install(
            &repo,
            "broken",
            "1.0.0",
            b"\0asm",
            "aaa",
            &serde_json::json!([]),
        )
        .await
        .expect("install");
        repo.set_enabled(row.id, true).await.expect("enable");
        repo.set_status(row.id, "loaded").await.expect("status");
        let host = WasmtimeHost::new(repo.clone()).expect("engine");
        host.on_trap(
            row.id,
            &trap(wasmtime::Trap::UnreachableCodeReached),
            "register-admin",
            TrapPath::Refresh,
        )
        .await;
        let now = repo
            .list()
            .await
            .expect("list")
            .into_iter()
            .find(|p| p.id == row.id)
            .expect("row");
        assert!(!now.enabled);
        assert_eq!(now.status, "errored");
    }
}

#[cfg(test)]
mod refusal_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use vyasa_common::AppError;
    use vyasa_db::repo::PluginsRepo;
    use vyasa_testkit::TestDb;

    use super::{HostEnv, WasmtimeHost, REFUSAL_TTL};
    use crate::broker::Broker;

    #[tokio::test]
    async fn an_errored_plugin_is_refused_from_memory_until_evicted() {
        let db = TestDb::new().await;
        let repo = PluginsRepo::new(db.pool().clone());
        let row = crate::lifecycle::install(
            &repo,
            "docs",
            "1.0.0",
            b"\0asm",
            "aaa",
            &serde_json::json!([]),
        )
        .await
        .expect("install");
        repo.set_enabled(row.id, true).await.expect("enable");
        let host = WasmtimeHost::new(repo.clone()).expect("engine");
        let env = HostEnv::background(
            Arc::new(Broker::new(repo.clone(), db.pool().clone())),
            db.pool().clone(),
        );
        host.mark_errored(row.id).await;
        // The first section reads the row and is refused.
        assert!(matches!(
            host.load(row.id, &env).await,
            Err(AppError::Validation { .. })
        ));
        // With the row gone, a lookup would say NotFound: the next sections
        // of the page are refused without reading the plugins table.
        repo.delete_plugin(row.id).await.expect("delete");
        for _ in 0..6 {
            assert!(
                matches!(
                    host.load(row.id, &env).await,
                    Err(AppError::Validation { .. })
                ),
                "a remembered refusal answers without a query"
            );
        }
        // Enable, disable and install evict: the next load reads the table again.
        host.evict(row.id).await;
        assert!(matches!(
            host.load(row.id, &env).await,
            Err(AppError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_remembered_refusal_expires_after_the_ttl() {
        let db = TestDb::new().await;
        let repo = PluginsRepo::new(db.pool().clone());
        let row = crate::lifecycle::install(
            &repo,
            "docs",
            "1.0.0",
            b"\0asm",
            "aaa",
            &serde_json::json!([]),
        )
        .await
        .expect("install");
        let host = WasmtimeHost::new(repo.clone()).expect("engine");
        let env = HostEnv::background(
            Arc::new(Broker::new(repo.clone(), db.pool().clone())),
            db.pool().clone(),
        );
        repo.set_enabled(row.id, false).await.expect("disable");
        // The first load reads the disabled row and remembers the refusal.
        assert!(matches!(
            host.load(row.id, &env).await,
            Err(AppError::Validation { .. })
        ));
        repo.delete_plugin(row.id).await.expect("delete");
        assert!(host.recent_refusal(row.id).is_some());
        // Age the entry past the TTL instead of sleeping a minute.
        let aged = Instant::now()
            .checked_sub(REFUSAL_TTL + Duration::from_secs(1))
            .expect("the monotonic clock is past one minute");
        host.refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&row.id)
            .expect("remembered")
            .0 = aged;
        assert!(host.recent_refusal(row.id).is_none());
        // An expired refusal is not used: the load reads the table again (the row is gone).
        assert!(matches!(
            host.load(row.id, &env).await,
            Err(AppError::NotFound { .. })
        ));
    }
}

#[cfg(test)]
mod strike_tests {
    use std::time::{Duration, Instant};

    use super::{TrapStrikes, STRIKE_WINDOW};

    #[test]
    fn strikes_count_inside_the_window_only() {
        let t0 = Instant::now();
        let mut s = TrapStrikes::default();
        assert_eq!(s.record(t0, STRIKE_WINDOW), 1);
        assert_eq!(s.record(t0 + Duration::from_secs(5), STRIKE_WINDOW), 2);
        // The first two fall out of the window; this is the first of a new run.
        assert_eq!(
            s.record(t0 + STRIKE_WINDOW + Duration::from_secs(60), STRIKE_WINDOW),
            1
        );
    }
}

/// Outcome of invoking a filter hook.
#[derive(Debug, Clone)]
pub enum InvokeOutcome {
    /// Content returned by the plugin (or its error text).
    Ok(String),
    /// The plugin trapped or exceeded limits; message recorded.
    Failed(String),
}

/// Hex sha256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

impl WasmtimeHost {
    /// Invokes the `action` export (fire-and-forget semantics handled by
    /// the caller).
    pub async fn invoke_action(
        &self,
        plugin_id: i64,
        kind: host::EventKind,
        payload_json: &str,
        env: &HostEnv,
    ) -> InvokeOutcome {
        let (bindings, mut store) = match self.begin_call(plugin_id, env).await {
            Ok(pair) => pair,
            Err(e) => return InvokeOutcome::Failed(e.to_string()),
        };
        match bindings.call_action(&mut store, kind, payload_json).await {
            Ok(Ok(())) => InvokeOutcome::Ok(String::new()),
            Ok(Err(e)) => InvokeOutcome::Failed(e),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Call).await;
                InvokeOutcome::Failed(msg)
            }
        }
    }

    /// Calls `register_blocks`, returning the raw JSON declaration.
    ///
    /// # Errors
    /// Returns [`AppError::internal`] on traps; load errors propagate.
    pub async fn call_register_blocks(
        &self,
        plugin_id: i64,
        env: &HostEnv,
    ) -> Result<String, AppError> {
        let (bindings, mut store) = self.begin_call(plugin_id, env).await?;
        match bindings.call_register_blocks(&mut store).await {
            Ok(s) => Ok(s),
            Err(trap) => Err(AppError::internal_msg(format!(
                "register_blocks trap: {}",
                Self::trap_reason(&trap)
            ))),
        }
    }

    /// Calls `register_routes`, returning the raw JSON declaration.
    ///
    /// # Errors
    /// Returns [`AppError::internal`] on traps; load errors propagate.
    pub async fn call_register_routes(
        &self,
        plugin_id: i64,
        env: &HostEnv,
    ) -> Result<String, AppError> {
        let (bindings, mut store) = self.begin_call(plugin_id, env).await?;
        match bindings.call_register_routes(&mut store).await {
            Ok(s) => Ok(s),
            Err(trap) => Err(AppError::internal_msg(format!(
                "register_routes trap: {}",
                Self::trap_reason(&trap)
            ))),
        }
    }
}

/// Which optional declaration to ask a plugin for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declaration {
    /// Periodic work: `[{ name, every-seconds }]`.
    Schedule,
    /// Admin settings form.
    Admin,
    /// Front-end CSS/JS.
    Assets,
    /// Custom post types.
    PostTypes,
    /// Custom taxonomies.
    Taxonomies,
}

impl Declaration {
    /// Name used in log lines and error messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "register-schedule",
            Self::Admin => "register-admin",
            Self::Assets => "register-assets",
            Self::PostTypes => "register-post-types",
            Self::Taxonomies => "register-taxonomies",
        }
    }
}

/// Outcome of a superset-world call.
///
/// `Unsupported` is not a failure: it is the answer for every plugin built
/// against the base world, and callers treat it as "this plugin declares
/// none of that" rather than as something to report or degrade.
#[derive(Debug, Clone)]
pub enum V2Outcome<T> {
    /// The component does not implement the superset world.
    Unsupported,
    /// The plugin answered.
    Ok(T),
    /// The plugin refused, trapped or could not be loaded.
    Failed(String),
}

impl<T> V2Outcome<T> {
    /// The value, or `None` for both "not implemented" and "failed".
    pub fn ok(self) -> Option<T> {
        match self {
            Self::Ok(v) => Some(v),
            _ => None,
        }
    }
}

impl WasmtimeHost {
    /// Serves one request through a plugin's `handle-request` export.
    pub async fn call_handle_request(
        &self,
        plugin_id: i64,
        req: &host::HttpRequest,
        env: &HostEnv,
    ) -> V2Outcome<host::HttpResponse> {
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        match bindings.call_handle_request(&mut store, req).await {
            Ok(Ok(response)) => V2Outcome::Ok(response),
            Ok(Err(message)) => V2Outcome::Failed(message),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Call).await;
                V2Outcome::Failed(msg)
            }
        }
    }

    /// Renders one plugin block instance.
    pub async fn call_render_block(
        &self,
        plugin_id: i64,
        kind: &str,
        attrs_json: &str,
        env: &HostEnv,
    ) -> V2Outcome<String> {
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        store.data_mut().ai_window = AiWindow::Render;
        match bindings
            .call_render_block(&mut store, kind, attrs_json)
            .await
        {
            Ok(Ok(html)) => V2Outcome::Ok(html),
            Ok(Err(message)) => V2Outcome::Failed(message),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Render).await;
                V2Outcome::Failed(msg)
            }
        }
    }

    /// Runs one declared scheduled task.
    pub async fn call_run_task(&self, plugin_id: i64, name: &str, env: &HostEnv) -> V2Outcome<()> {
        self.call_run_task_with(plugin_id, name, env, false).await
    }

    /// [`Self::call_run_task`], under the extended budget when `extended`
    /// is asked for **and** the plugin holds `tasks:extended`; otherwise
    /// an ordinary run. The larger quotas apply for the call's duration.
    pub async fn call_run_task_with(
        &self,
        plugin_id: i64,
        name: &str,
        env: &HostEnv,
        extended: bool,
    ) -> V2Outcome<()> {
        let granted = extended
            && env
                .broker
                .check_capability(plugin_id, &crate::capabilities::Capability::TasksExtended)
                .await
                == crate::broker::Decision::Allowed;
        let extended_env;
        let env = if granted {
            extended_env = HostEnv {
                broker: env.broker.clone(),
                dest: env.dest.clone(),
                viewer: env.viewer.clone(),
                budget: TaskBudget::Extended,
            };
            &extended_env
        } else {
            env
        };
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        match bindings.call_run_task(&mut store, name).await {
            Ok(Ok(())) => V2Outcome::Ok(()),
            Ok(Err(message)) => V2Outcome::Failed(message),
            Err(trap) => {
                let msg = Self::trap_reason(&trap);
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Call).await;
                V2Outcome::Failed(msg)
            }
        }
    }

    /// Asks a plugin for one of its optional declarations.
    ///
    /// One method rather than four near-identical ones: the only thing
    /// that varies is which export to call.
    pub async fn call_declaration(
        &self,
        plugin_id: i64,
        which: Declaration,
        env: &HostEnv,
    ) -> V2Outcome<String> {
        self.declaration_call(plugin_id, which, env, TrapPath::Call)
            .await
    }

    /// [`Self::call_declaration`] for a declaration the caller already holds from load and only re-reads (the
    /// settings form the admin refreshes while it is on screen).
    ///
    /// A time or fuel trap here evicts the instance but records no strike and leaves the plugin's status alone:
    /// polling a status line must not be able to disable a plugin. Any other trap is handled as on every call.
    pub async fn call_declaration_refresh(
        &self,
        plugin_id: i64,
        which: Declaration,
        env: &HostEnv,
    ) -> V2Outcome<String> {
        self.declaration_call(plugin_id, which, env, TrapPath::Refresh)
            .await
    }

    async fn declaration_call(
        &self,
        plugin_id: i64,
        which: Declaration,
        env: &HostEnv,
        path: TrapPath,
    ) -> V2Outcome<String> {
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        let called = match which {
            Declaration::Schedule => bindings.call_register_schedule(&mut store).await,
            Declaration::Admin => bindings.call_register_admin(&mut store).await,
            Declaration::Assets => bindings.call_register_assets(&mut store).await,
            Declaration::PostTypes => bindings.call_register_post_types(&mut store).await,
            Declaration::Taxonomies => bindings.call_register_taxonomies(&mut store).await,
        };
        match called {
            Ok(json) => V2Outcome::Ok(json),
            Err(trap) => {
                let msg = format!("{}: {}", which.as_str(), Self::trap_reason(&trap));
                self.on_trap(plugin_id, &trap, &msg, path).await;
                V2Outcome::Failed(msg)
            }
        }
    }
}

impl WasmtimeHost {
    /// Runs one string-keyed filter point.
    ///
    /// The payload comes back unchanged when the plugin does not handle the
    /// point, so a caller can chain plugins without knowing which of them
    /// cares about what.
    ///
    /// For a call the site depends on, such as collecting a plugin's surface at load: a resource trap counts as a
    /// strike. A page render for a reader uses [`Self::call_filter_at_render`].
    pub async fn call_filter_at(
        &self,
        plugin_id: i64,
        point: &str,
        payload: &str,
        env: &HostEnv,
    ) -> V2Outcome<String> {
        self.filter_at(plugin_id, point, payload, env, TrapPath::Call)
            .await
    }

    /// [`Self::call_filter_at`] for part of a page rendered for a reader (a title, an excerpt, a section): a
    /// resource trap evicts the plugin and is not a strike.
    pub async fn call_filter_at_render(
        &self,
        plugin_id: i64,
        point: &str,
        payload: &str,
        env: &HostEnv,
    ) -> V2Outcome<String> {
        self.filter_at(plugin_id, point, payload, env, TrapPath::Render)
            .await
    }

    async fn filter_at(
        &self,
        plugin_id: i64,
        point: &str,
        payload: &str,
        env: &HostEnv,
        path: TrapPath,
    ) -> V2Outcome<String> {
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        // Filter points are titles, excerpts and sections of a page being
        // rendered for someone, or the surface a plugin declares through them.
        store.data_mut().ai_window = AiWindow::Render;
        match bindings.call_filter_at(&mut store, point, payload).await {
            Ok(out) => V2Outcome::Ok(out),
            Err(trap) => {
                let msg = format!("filter-at {point}: {}", Self::trap_reason(&trap));
                self.on_trap(plugin_id, &trap, &msg, path).await;
                V2Outcome::Failed(msg)
            }
        }
    }

    /// Fires one string-keyed event.
    pub async fn call_on_event(
        &self,
        plugin_id: i64,
        name: &str,
        payload_json: &str,
        env: &HostEnv,
    ) -> V2Outcome<()> {
        let (bindings, mut store) = match self.begin_call_v2(plugin_id, env).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return V2Outcome::Unsupported,
            Err(e) => return V2Outcome::Failed(e.to_string()),
        };
        match bindings.call_on_event(&mut store, name, payload_json).await {
            Ok(Ok(())) => V2Outcome::Ok(()),
            Ok(Err(message)) => V2Outcome::Failed(message),
            Err(trap) => {
                let msg = format!("on-event {name}: {}", Self::trap_reason(&trap));
                self.on_trap(plugin_id, &trap, &msg, TrapPath::Call).await;
                V2Outcome::Failed(msg)
            }
        }
    }
}

#[cfg(test)]
mod guest_time_tests {
    use super::{deadline_update, CallClock};
    use std::time::{Duration, Instant};

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn clock(started: Instant, in_host: Duration, host_since: Option<Instant>) -> CallClock {
        CallClock {
            started,
            in_host,
            host_since,
            depth: u32::from(host_since.is_some()),
        }
    }

    #[test]
    fn time_in_host_calls_is_not_the_guests() {
        let t0 = Instant::now();
        // 2 s of wall clock, 1.5 s of it in a slow kv_get: the guest has 1.5 s left of its 2 s.
        let c = clock(t0, Duration::from_millis(1500), None);
        assert_eq!(
            deadline_update(&c, t0 + S(2), S(2), S(10)),
            Some(Duration::from_millis(1500))
        );
        // A host call still running counts as host time too.
        let c = clock(t0, Duration::ZERO, Some(t0 + Duration::from_millis(100)));
        assert_eq!(
            deadline_update(&c, t0 + S(2), S(2), S(10)),
            Some(Duration::from_millis(1900))
        );
    }

    #[test]
    fn the_guests_own_time_and_the_wall_ceiling_still_stop_a_call() {
        let t0 = Instant::now();
        assert_eq!(
            deadline_update(&clock(t0, Duration::ZERO, None), t0 + S(2), S(2), S(10)),
            None
        );
        // Host calls only: the ceiling ends it.
        assert_eq!(
            deadline_update(&clock(t0, S(10), None), t0 + S(10), S(2), S(10)),
            None
        );
        // Close to the ceiling: only what is left of it.
        assert_eq!(
            deadline_update(
                &clock(t0, S(9), None),
                t0 + Duration::from_millis(9500),
                S(2),
                S(10)
            ),
            Some(Duration::from_millis(500))
        );
    }
}

#[cfg(test)]
mod host_call_bound_tests {
    use super::*;

    #[tokio::test]
    async fn a_host_call_past_its_bound_is_an_error_for_the_guest_not_a_hang() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<u32, String>(1)
        };
        let started = std::time::Instant::now();
        let out = bounded("kv_get", Duration::from_millis(20), slow).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        let err = out.expect_err("a slow import must give up at its bound");
        assert!(err.starts_with(HOST_CALL_TIMEOUT), "{err}");
        assert!(err.contains("kv_get"), "{err}");
        // A bound below one second reads in milliseconds, not "0 s".
        assert!(err.contains("took longer than 20 ms"), "{err}");
    }

    #[tokio::test]
    async fn a_zero_bound_answers_at_once_without_starting_the_import() {
        let started = std::sync::atomic::AtomicBool::new(false);
        let out = bounded("kv_set", Duration::ZERO, async {
            started.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok::<u32, String>(1)
        })
        .await;
        let err = out.expect_err("no time is left for the import");
        assert!(err.starts_with(HOST_CALL_TIMEOUT), "{err}");
        assert!(err.contains("not started"), "{err}");
        assert!(!started.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// Review f2923b3e9: an import capped at exactly the wall ceiling was cut there, and the epoch check then
    /// stopped the call as the error was lowered into the guest. Capped HOST_CALL_MARGIN earlier, the guest
    /// resumes with time left.
    #[test]
    fn an_import_cut_at_its_capped_bound_leaves_the_guest_time_to_take_the_error() {
        let t = CallTimer::start(Duration::from_millis(200), Duration::from_secs(10));
        let t0 = t.lock().started;
        {
            // The guest is inside an import from the start.
            let mut c = t.lock();
            c.host_since = Some(t0);
            c.depth = 1;
        }
        let cut = t.cap(Duration::from_secs(30), t0);
        assert_eq!(cut, Duration::from_millis(9_500));
        // Where the import is cut, the call still has time: the guest gets the error, not an interrupt.
        assert!(t.left(t0 + cut).is_some());
        // At the ceiling itself it would not have.
        assert!(t.left(t0 + Duration::from_secs(10)).is_none());
        // A shorter bound is not changed, and inside the margin no import starts.
        assert_eq!(t.cap(Duration::from_secs(5), t0), Duration::from_secs(5));
        assert_eq!(
            t.cap(Duration::from_secs(5), t0 + Duration::from_millis(9_600)),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn a_host_call_inside_its_bound_returns_its_own_result() {
        let ok = bounded("kv_get", Duration::from_secs(5), async {
            Ok::<u32, String>(7)
        })
        .await;
        assert_eq!(ok, Ok(7));
        let err = bounded("kv_get", Duration::from_secs(5), async {
            Err::<u32, String>("quota".into())
        })
        .await;
        assert_eq!(err, Err(String::from("quota")));
    }

    #[test]
    fn the_bounds_fit_inside_the_calls_wall_ceiling_for_an_extended_task() {
        // An extended task's ceiling is its guest budget + 60 s; one import never takes all of it.
        assert!(HOST_NET_LIMIT < host_wait_allowance(TaskBudget::Extended));
        assert!(HOST_READ_LIMIT < HOST_WRITE_LIMIT && HOST_WRITE_LIMIT < HOST_NET_LIMIT);
    }
}

#[cfg(test)]
mod call_hook_tests {
    //! The call hook on a real store: wasmtime brackets the epoch check (`new_epoch`) in the same host-call hooks
    //! as an import, and the check runs inside an import that calls back into the guest (a reply lowered through
    //! `cabi_realloc`). A core module stands in for the component: its import sleeps past the deadline and then
    //! calls the guest's `realloc`, whose entry check is where the deadline comes due.
    use super::{charge_guest_time_only, TaskBudget, EPOCH_TICK_MILLIS};
    use std::time::Duration;
    use wasmtime::{Caller, Config, Engine, Linker, Module, Store, Trap};

    const GUEST: &str = r#"(module
        (import "host" "slow" (func $slow))
        (func (export "realloc") (result i32) i32.const 0)
        (func (export "run") call $slow)
        (func (export "spin") (loop br 0)))"#;

    /// Runs `export` with a guest budget of 4 ticks (200 ms) while a thread ticks the epoch.
    fn call(export: &str) -> wasmtime::Result<()> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let module = Module::new(&engine, GUEST)?;
        let mut linker = Linker::new(&engine);
        linker.func_wrap(
            "host",
            "slow",
            |mut caller: Caller<'_, ()>| -> wasmtime::Result<()> {
                // A slow database read, longer than the guest's whole budget, then the reply's lowering.
                std::thread::sleep(Duration::from_millis(500));
                let realloc = caller
                    .get_export("realloc")
                    .and_then(wasmtime::Extern::into_func)
                    .ok_or_else(|| wasmtime::Error::msg("no realloc"))?
                    .typed::<(), i32>(&caller)?;
                realloc.call(&mut caller, ())?;
                Ok(())
            },
        )?;
        let mut store = Store::new(&engine, ());
        let ticks = 4;
        store.set_epoch_deadline(ticks);
        charge_guest_time_only(&mut store, ticks, TaskBudget::Ordinary);
        let instance = linker.instantiate(&mut store, &module)?;
        let run = instance.get_typed_func::<(), ()>(&mut store, export)?;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = {
            let (engine, done) = (engine.clone(), std::sync::Arc::clone(&done));
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(EPOCH_TICK_MILLIS));
                    engine.increment_epoch();
                }
            })
        };
        let out = run.call(&mut store, ());
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = ticker.join();
        out
    }

    #[test]
    fn a_slow_import_that_lowers_a_reply_is_not_charged_to_the_guest() {
        call("run").expect("the 500 ms in the import is host time, not the guest's 200 ms");
    }

    #[test]
    fn a_guest_that_spins_is_still_interrupted() {
        let err = call("spin").expect_err("a spinning guest runs out of its budget");
        assert_eq!(
            err.downcast_ref::<Trap>(),
            Some(&Trap::Interrupt),
            "{err:?}"
        );
    }
}
