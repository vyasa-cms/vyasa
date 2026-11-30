//! Plugin sections: the designer's extension contract (phase 54).
//!
//! A plugin declares sections through the `register-sections` filter point
//! and renders them through `render-section` — string-keyed points, not
//! new exports, because that is how `host.wit` says new surfaces arrive
//! without invalidating installed binaries. This module is the bridge from
//! those declarations into the themes crate's `DynBlockRegistry`: an
//! adapter per declared kind, assembled beside the built-ins whenever a
//! page renders or a layout validates.
//!
//! The host resolves bindings and hands entries in; the plugin never
//! queries. A section renderer therefore needs no database capability, and
//! visibility rules stay enforced in exactly one place (the phase-53 query
//! path).

use std::sync::Arc;

use vyasa_plugins::host::{HostEnv, V2Outcome};
use vyasa_themes::{
    Binding, BlockPayload, DynBlockRegistry, DynamicBlock, EntryContextData, MapSettings,
    ResolveContext, TocEntryData, TreeNodeData,
};

use crate::plugin_surface::SectionDecl;
use crate::state::AppState;

/// Interned copies of plugin-supplied strings.
///
/// [`DynamicBlock`] hands out `&'static str`, which built-ins satisfy with
/// literals. Plugin kinds are runtime strings, so they are interned the
/// way `PostType::register` interns type names: each distinct string leaks
/// once, bounded, which is what buys the lifetime. The cap is generous —
/// kinds and descriptions across every plugin a site will ever enable —
/// and hitting it degrades to a placeholder rather than growing forever.
static INTERNED: std::sync::RwLock<Option<std::collections::BTreeSet<&'static str>>> =
    std::sync::RwLock::new(None);

const MAX_INTERNED: usize = 1024;

fn intern(value: &str) -> Option<&'static str> {
    let mut guard = INTERNED.write().ok()?;
    let set = guard.get_or_insert_with(std::collections::BTreeSet::new);
    if let Some(found) = set.get(value) {
        return Some(found);
    }
    if set.len() >= MAX_INTERNED {
        return None;
    }
    let leaked: &'static str = Box::leak(value.to_owned().into_boxed_str());
    set.insert(leaked);
    Some(leaked)
}

/// Interned inline-key slices, keyed by kind so re-enabling a plugin
/// never leaks a second copy.
static SLICES: std::sync::RwLock<
    Option<std::collections::BTreeMap<String, &'static [&'static str]>>,
> = std::sync::RwLock::new(None);

fn intern_slice(kind: &str, refs: Vec<&'static str>) -> Option<&'static [&'static str]> {
    let mut guard = SLICES.write().ok()?;
    let map = guard.get_or_insert_with(std::collections::BTreeMap::new);
    if let Some(found) = map.get(kind) {
        return Some(found);
    }
    if map.len() >= 256 {
        return None;
    }
    let leaked: &'static [&'static str] = Box::leak(refs.into_boxed_slice());
    map.insert(kind.to_owned(), leaked);
    Some(leaked)
}

/// The insert-library category, mapped to the closed set the admin knows.
/// Anything unrecognised lands in `content`, which keeps it reachable.
fn category_static(raw: &str) -> &'static str {
    match raw {
        "structure" => "structure",
        "marketing" => "marketing",
        "navigation" => "navigation",
        "commerce" => "commerce",
        "community" => "community",
        "media" => "media",
        _ => "content",
    }
}

/// One plugin section as the registry sees it.
pub struct PluginSection {
    kind: &'static str,
    description: &'static str,
    category: &'static str,
    inline: &'static [&'static str],
    decl: SectionDecl,
    host: Arc<vyasa_plugins::host::WasmtimeHost>,
    broker: Arc<vyasa_plugins::broker::Broker>,
    pool: sqlx::PgPool,
    /// Shared with the plugin surface: the registry is rebuilt on every
    /// render, so the last good HTML cannot live on the adapter.
    last_good: Arc<LastGood>,
}

/// Bytes of last-good HTML kept across all sections; past this the store is
/// cleared rather than evicted.
const LAST_GOOD_BYTES: usize = 8 * 1024 * 1024;

/// Key of one cached render: plugin, kind, post, editor flag, settings.
type LastGoodKey = (i64, String, String, bool, String);

/// Last good HTML per (plugin, kind, post, editor, settings): a render that
/// fails (a trap, a timeout) serves this instead of an empty hole. Studio
/// previews (`editor`) are keyed apart so a public request never gets one.
#[derive(Default)]
pub struct LastGood {
    inner: std::sync::Mutex<LastGoodInner>,
}

#[derive(Default)]
struct LastGoodInner {
    map: std::collections::HashMap<LastGoodKey, String>,
    bytes: usize,
}

impl LastGood {
    fn get(&self, key: &LastGoodKey) -> Option<String> {
        self.inner.lock().ok()?.map.get(key).cloned()
    }

    fn put(&self, key: LastGoodKey, html: &str) {
        self.put_capped(key, html, LAST_GOOD_BYTES);
    }

    fn put_capped(&self, key: LastGoodKey, html: &str, cap: usize) {
        if html.len() > cap {
            return;
        }
        let Ok(mut g) = self.inner.lock() else { return };
        if let Some(old) = g.map.remove(&key) {
            g.bytes -= old.len();
        }
        if g.bytes + html.len() > cap {
            g.map.clear();
            g.bytes = 0;
        }
        g.bytes += html.len();
        g.map.insert(key, html.to_owned());
    }

    /// Drops every entry of one plugin (its sections were dropped).
    pub fn forget_plugin(&self, plugin_id: i64) {
        if let Ok(mut g) = self.inner.lock() {
            let mut freed = 0;
            g.map.retain(|k, v| {
                let keep = k.0 != plugin_id;
                if !keep {
                    freed += v.len();
                }
                keep
            });
            g.bytes -= freed;
        }
    }
}

impl PluginSection {
    /// Builds the adapter, or `None` when the intern table is full — in
    /// which case the kind renders as unresolved rather than half-works.
    fn new(decl: SectionDecl, state: &AppState) -> Option<Self> {
        let kind = intern(&decl.kind)?;
        let description = intern(&decl.description)?;
        let category = category_static(&decl.category);
        let inline_refs: Option<Vec<&'static str>> =
            decl.inline.iter().map(|k| intern(k)).collect();
        let inline: &'static [&'static str] = match inline_refs {
            Some(v) if v.is_empty() => &[],
            Some(v) => intern_slice(&decl.kind, v)?,
            None => return None,
        };
        Some(Self {
            kind,
            description,
            category,
            inline,
            decl,
            host: Arc::clone(&state.plugin_host),
            broker: Arc::clone(&state.broker),
            pool: state.pool.clone(),
            last_good: state.plugin_surface.last_good(),
        })
    }
}

impl DynamicBlock for PluginSection {
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn settings_schema(&self) -> serde_json::Value {
        self.decl.schema.clone()
    }
    fn category(&self) -> &'static str {
        self.category
    }
    fn sample(&self) -> serde_json::Value {
        self.decl.sample.clone()
    }
    fn inline_editable(&self) -> &'static [&'static str] {
        self.inline
    }
    fn validate_settings(
        &self,
        settings: &MapSettings,
    ) -> Vec<vyasa_themes::tokens::TokenDiagnostic> {
        // The plugin owns its schema; the host owns the binding contract.
        // Full JSON-Schema enforcement is no more the host's job here than
        // it is for editor blocks — but a malformed `bind` is host
        // territory, because the host is what resolves it.
        let mut out = Vec::new();
        if self.decl.binds {
            if let Err(errors) = Binding::from_settings(settings) {
                for message in errors {
                    out.push(vyasa_themes::tokens::TokenDiagnostic::Error {
                        path: format!("{}.settings", self.kind),
                        message,
                    });
                }
            }
        }
        out
    }
    fn resolve<'a>(
        &'a self,
        ctx: &'a ResolveContext<'a>,
        settings: &'a MapSettings,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<BlockPayload, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            // The host resolves the binding with the same query path and
            // the same visibility rules every core section uses.
            let bound = if self.decl.binds {
                match Binding::from_settings(settings) {
                    Ok(Some(bind)) => ctx.queries.bound_entries(&bind).await.unwrap_or_default(),
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };
            let bound_json: Vec<serde_json::Value> = bound
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "id": p.id,
                        "title": p.title,
                        "url": p.url,
                        "excerpt": p.excerpt,
                        "date": p.date,
                        "thumb_url": p.thumb_url,
                    })
                })
                .collect();
            let mut payload = serde_json::json!({
                "kind": self.decl.kind,
                "settings": serde_json::to_value(settings).unwrap_or_default(),
                "bound": bound_json,
                "editor": ctx.editor,
            });
            // What the section asked for besides its settings. A failure to
            // fetch it degrades to no `context`, never to an error page.
            if let (false, Some(post_id)) = (self.decl.context.is_empty(), ctx.post_id) {
                let entry = ctx.queries.entry_context(post_id).await.ok().flatten();
                let wants = |key: &str| self.decl.context.iter().any(|k| k == key);
                let tree = match (&entry, wants("tree")) {
                    (Some(e), true) => ctx.queries.tree(&e.post_type).await.unwrap_or_default(),
                    _ => Vec::new(),
                };
                let toc = match (ctx.content_blocks, wants("toc")) {
                    (Some(blocks), true) => vyasa_themes::toc_of(blocks),
                    _ => Vec::new(),
                };
                if let Some(context) = context_json(&self.decl.context, entry.as_ref(), &tree, &toc)
                {
                    payload["context"] = context;
                }
            }
            let cache_key: LastGoodKey = (
                self.decl.plugin_id,
                self.decl.kind.clone(),
                ctx.post_id.map(|p| p.to_string()).unwrap_or_default(),
                ctx.editor,
                payload["settings"].to_string(),
            );
            let payload = payload.to_string();

            let env = HostEnv::background(Arc::clone(&self.broker), self.pool.clone());
            let reply = self
                .host
                .call_filter_at_render(
                    self.decl.plugin_id,
                    crate::plugin_hooks::filters::RENDER_SECTION,
                    &payload,
                    &env,
                )
                .await;
            // An unchanged payload is the contract's way of saying "not
            // mine"; empty is a render that chose to show nothing; a trap
            // or an old binary reads the same. All of them degrade instead
            // of erroring: one broken section must not take the page down.
            Ok(BlockPayload::Html(settle(
                &self.last_good,
                cache_key,
                &self.decl.kind,
                self.decl.plugin_id,
                &payload,
                reply,
            )))
        })
    }
}

/// True at most once a minute for each plugin and section kind, so a section that always fails logs once a minute,
/// not once per page view.
fn first_failure_this_minute(plugin_id: i64, kind: &str) -> bool {
    static LAST: std::sync::Mutex<
        Option<std::collections::HashMap<(i64, String), std::time::Instant>>,
    > = std::sync::Mutex::new(None);
    let mut guard = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let all = guard.get_or_insert_with(std::collections::HashMap::new);
    let now = std::time::Instant::now();
    all.retain(|_, at| now.duration_since(*at) < std::time::Duration::from_secs(60));
    let key = (plugin_id, kind.to_string());
    if all.contains_key(&key) {
        return false;
    }
    all.insert(key, now);
    true
}

/// Turns a render reply into the section's HTML. A good reply is stored as
/// the last good copy; a failed one (a trap or a timeout) is logged at most
/// once a minute and serves the stored copy when there is one, else the
/// unresolved comment. An empty (or blank) reply is a render that chose to
/// show nothing, such as a table of contents for a page without headings:
/// it renders as nothing at all, and is stored as the last good copy (empty),
/// so a later failure of the same key shows nothing too, not older HTML. An
/// echo and an old binary give the unresolved comment; neither touches the
/// store.
fn settle(
    store: &LastGood,
    key: LastGoodKey,
    kind: &str,
    plugin_id: i64,
    payload: &str,
    reply: V2Outcome<String>,
) -> String {
    // Same widened allowlist plugin blocks pass through, wrapped so the
    // theme's custom properties cascade into the markup. The wrapper
    // attribute is `data-plugin`, not `data-section`: that name belongs to
    // section *ids* and the studio's canvas resolves clicks by it.
    let wrap = |html: &str| {
        format!(
            "<div class=\"vy-plugin-section\" data-plugin=\"{}\">{}</div>",
            vyasa_themes::renderer::esc(kind),
            vyasa_themes::renderer::sanitize_plugin_html(html)
        )
    };
    let unresolved = || {
        format!(
            "<!-- vyasa: unresolved plugin section {} -->",
            vyasa_themes::renderer::esc(kind)
        )
    };
    match reply {
        V2Outcome::Ok(html) if html.trim().is_empty() => {
            store.put(key, "");
            String::new()
        }
        V2Outcome::Ok(html) if html != payload => {
            let out = wrap(&html);
            store.put(key, &html);
            out
        }
        V2Outcome::Failed(reason) => {
            if first_failure_this_minute(plugin_id, kind) {
                tracing::warn!(plugin_id, kind, "plugin section render failed: {reason}");
            }
            match store.get(&key) {
                Some(h) if h.is_empty() => String::new(),
                Some(h) => wrap(&h),
                None => unresolved(),
            }
        }
        V2Outcome::Ok(_) | V2Outcome::Unsupported => unresolved(),
    }
}

fn node_json(node: &TreeNodeData) -> serde_json::Value {
    serde_json::json!({
        "id": node.id.to_string(),
        "parent_id": node.parent_id.map(|p| p.to_string()),
        "position": node.position,
        "title": node.title,
        "slug": node.slug,
        "url": node.url,
        "fields": node.fields,
    })
}

/// The `context` a section receives: only the keys it asked for (`entry`,
/// `tree`, `toc`), ids as strings. `None` when it asked for nothing or no
/// entry of a hierarchical type is in play.
fn context_json(
    wanted: &[String],
    entry: Option<&EntryContextData>,
    tree: &[TreeNodeData],
    toc: &[TocEntryData],
) -> Option<serde_json::Value> {
    let entry = entry?;
    let wants = |key: &str| wanted.iter().any(|k| k == key);
    let mut out = serde_json::Map::new();
    if wants("entry") {
        let mut value = node_json(&entry.node);
        value["post_type"] = serde_json::Value::String(entry.post_type.clone());
        value["ancestors"] = entry
            .ancestors
            .iter()
            .map(|id| serde_json::Value::String(id.to_string()))
            .collect();
        out.insert("entry".into(), value);
    }
    if wants("tree") {
        out.insert(
            "tree".into(),
            tree.iter().map(node_json).collect::<Vec<_>>().into(),
        );
    }
    if wants("toc") {
        out.insert(
            "toc".into(),
            toc.iter()
                .map(|t| serde_json::json!({"level": t.level, "anchor": t.anchor, "text": t.text}))
                .collect::<Vec<_>>()
                .into(),
        );
    }
    (!out.is_empty()).then_some(serde_json::Value::Object(out))
}

/// The live registry: built-ins plus every enabled plugin's sections.
///
/// Assembled per use rather than cached — the surface changes when plugins
/// toggle, and the built-in half is already cheap to build.
pub async fn registry_with_plugins(state: &AppState) -> DynBlockRegistry {
    let mut registry = vyasa_themes::builtin_registry();
    for decl in state.plugin_surface.sections().await {
        // A core kind can never be shadowed: the grammar requires a slash
        // and the registry refuses redefinition anyway.
        if let Some(section) = PluginSection::new(decl, state) {
            registry.register(Arc::new(section));
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_section_logs_once_a_minute() {
        assert!(first_failure_this_minute(-7, "t/once"));
        assert!(!first_failure_this_minute(-7, "t/once"));
        assert!(first_failure_this_minute(-7, "t/other"), "per kind");
        assert!(first_failure_this_minute(-8, "t/once"), "per plugin");
    }

    fn key(plugin: i64, editor: bool) -> LastGoodKey {
        (
            plugin,
            "docs/sidebar".into(),
            "7".into(),
            editor,
            "{}".into(),
        )
    }

    fn run(store: &LastGood, reply: V2Outcome<String>) -> String {
        settle(store, key(1, false), "hero", 1, "{}", reply)
    }

    #[test]
    fn a_good_reply_is_wrapped_and_stored() {
        let s = LastGood::default();
        let out = run(&s, V2Outcome::Ok("<p>hi</p>".into()));
        assert!(out.contains("vy-plugin-section") && out.contains("<p>hi</p>"));
        assert_eq!(s.get(&key(1, false)).as_deref(), Some("<p>hi</p>"));
    }

    #[test]
    fn a_failure_serves_the_stored_copy_wrapped() {
        let s = LastGood::default();
        s.put(key(1, false), "<p>old</p><script>x</script>");
        let out = run(&s, V2Outcome::Failed("trap".into()));
        assert!(out.contains("vy-plugin-section") && out.contains("<p>old</p>"));
        assert!(!out.contains("<script"));
    }

    #[test]
    fn a_failure_with_nothing_stored_is_the_comment() {
        let s = LastGood::default();
        let out = run(&s, V2Outcome::Failed("trap".into()));
        assert_eq!(out, "<!-- vyasa: unresolved plugin section hero -->");
    }

    #[test]
    fn echo_and_unsupported_leave_the_store_alone_and_blank_replaces_it() {
        let s = LastGood::default();
        s.put(key(1, false), "<p>old</p>");
        for reply in [V2Outcome::Ok("{}".into()), V2Outcome::Unsupported] {
            let out = run(&s, reply);
            assert!(out.starts_with("<!-- vyasa: unresolved"));
            assert_eq!(s.get(&key(1, false)).as_deref(), Some("<p>old</p>"));
        }
        // A blank reply is a render that chose to show nothing: no comment,
        // and it is the last good copy now, so a later failure shows nothing
        // rather than the older HTML.
        for blank in ["", " \n"] {
            s.put(key(1, false), "<p>old</p>");
            assert_eq!(run(&s, V2Outcome::Ok(blank.into())), "");
            assert_eq!(s.get(&key(1, false)).as_deref(), Some(""));
            assert_eq!(run(&s, V2Outcome::Failed("trap".into())), "");
        }
        let empty = LastGood::default();
        run(&empty, V2Outcome::Ok("{}".into()));
        assert!(empty.get(&key(1, false)).is_none());
    }

    #[test]
    fn an_empty_store_has_nothing_to_serve() {
        assert!(LastGood::default().get(&key(1, false)).is_none());
    }

    #[test]
    fn a_failed_render_reads_back_the_last_good_one_from_the_shared_store() {
        // The registry is rebuilt per render; the store outlives it.
        let shared = Arc::new(LastGood::default());
        shared.put(key(1, false), "<nav>ok</nav>");
        let again = Arc::clone(&shared);
        assert_eq!(again.get(&key(1, false)).as_deref(), Some("<nav>ok</nav>"));
    }

    #[test]
    fn a_studio_preview_is_never_served_to_the_public() {
        let s = LastGood::default();
        s.put(key(1, true), "<nav>draft</nav>");
        assert!(s.get(&key(1, false)).is_none());
        assert!(s.get(&key(1, true)).is_some());
    }

    #[test]
    fn the_store_is_bounded_by_bytes_and_forgets_a_plugin() {
        let s = LastGood::default();
        s.put_capped(key(1, false), "aaaa", 10);
        s.put_capped(key(2, false), "bbbbbb", 10);
        s.put_capped(key(3, false), "cccccc", 10);
        assert!(s.get(&key(1, false)).is_none(), "cleared past the cap");
        assert!(s.get(&key(3, false)).is_some());
        s.put_capped(key(9, false), &"x".repeat(11), 10);
        assert!(
            s.get(&key(9, false)).is_none(),
            "one entry over the cap is not kept"
        );
        s.forget_plugin(3);
        assert!(s.get(&key(3, false)).is_none());
        assert_eq!(s.inner.lock().unwrap().bytes, 0);
    }

    fn node(id: i64, parent: Option<i64>, title: &str) -> TreeNodeData {
        TreeNodeData {
            id,
            parent_id: parent,
            position: 10,
            title: title.to_owned(),
            slug: title.to_lowercase(),
            url: format!("/docs/{}", title.to_lowercase()),
            fields: serde_json::Map::new(),
        }
    }

    #[test]
    fn only_the_requested_keys_are_present_and_ids_are_strings() {
        let entry = EntryContextData {
            node: node(2, Some(1), "Install"),
            post_type: "doc".into(),
            ancestors: vec![1],
        };
        let tree = vec![node(1, None, "Guides"), node(2, Some(1), "Install")];
        let toc = vec![vyasa_themes::TocEntryData {
            level: 2,
            anchor: "#vy-h-1".into(),
            text: "A".into(),
        }];
        let all = context_json(
            &["entry".into(), "tree".into(), "toc".into()],
            Some(&entry),
            &tree,
            &toc,
        )
        .expect("some");
        assert_eq!(all["entry"]["id"], "2");
        assert_eq!(all["entry"]["ancestors"], serde_json::json!(["1"]));
        assert_eq!(all["tree"][1]["parent_id"], "1");
        assert_eq!(all["toc"][0]["anchor"], "#vy-h-1");
        let only_toc = context_json(&["toc".into()], Some(&entry), &tree, &toc).expect("some");
        assert!(only_toc.get("entry").is_none() && only_toc.get("tree").is_none());
        assert!(
            context_json(&[], Some(&entry), &tree, &toc).is_none(),
            "asks for nothing, sees nothing new"
        );
        assert!(
            context_json(&["tree".into()], None, &tree, &toc).is_none(),
            "no entry in play: no context"
        );
    }
}
