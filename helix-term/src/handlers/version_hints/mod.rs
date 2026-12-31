mod cargo_toml;
mod go_mod;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use helix_core::text_annotations::InlineAnnotation;
use helix_event::{register_hook, send_blocking, AsyncHook};
use helix_view::{
    events::{ConfigDidChange, DocumentDidChange, DocumentDidOpen},
    handlers::{Handlers, VersionHintsEvent},
    Document, DocumentId, Editor,
};
use parking_lot::Mutex;

const SUCCESS_TTL: Duration = Duration::from_secs(10 * 60);
const FAILURE_TTL: Duration = Duration::from_secs(60);
const DOCUMENT_CHANGE_DEBOUNCE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DependencySpec {
    pub name: String,
    pub version: String,
    /// Character index immediately after the version string.
    pub hint_char_idx: usize,
}

pub(super) struct FetchResult {
    pub versions: HashMap<String, Option<String>>,
    pub cli_unavailable: bool,
}

pub(super) trait DependencyVersionPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn matches(&self, doc: &Document) -> bool;
    fn parse_dependencies(&self, text: &str) -> Vec<DependencySpec>;
    fn hint_label(&self, declared_version: &str, latest_version: &str) -> String;
    fn fetch(
        &self,
        dir: Option<PathBuf>,
        dependencies: Vec<String>,
        skip_cli: bool,
    ) -> Pin<Box<dyn Future<Output = FetchResult> + Send + 'static>>;
}

pub(super) fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("helix/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn plugins() -> &'static [Arc<dyn DependencyVersionPlugin>] {
    static PLUGINS: LazyLock<Vec<Arc<dyn DependencyVersionPlugin>>> = LazyLock::new(|| {
        vec![
            Arc::new(go_mod::GoModPlugin),
            Arc::new(cargo_toml::CargoTomlPlugin),
        ]
    });
    &PLUGINS
}

fn plugin_for_doc(doc: &Document) -> Option<&'static Arc<dyn DependencyVersionPlugin>> {
    plugins().iter().find(|plugin| plugin.matches(doc))
}

fn is_supported_doc(doc: &Document) -> bool {
    plugin_for_doc(doc).is_some()
}

pub(super) fn build_annotations(
    plugin: &dyn DependencyVersionPlugin,
    specs: &[DependencySpec],
    latest_for: impl Fn(&str) -> Option<String>,
) -> Vec<InlineAnnotation> {
    let mut annotations: Vec<_> = specs
        .iter()
        .filter_map(|spec| {
            let latest = latest_for(&spec.name)?;
            Some(InlineAnnotation::new(
                spec.hint_char_idx,
                plugin.hint_label(&spec.version, &latest),
            ))
        })
        .collect();
    annotations.sort_by_key(|annotation| annotation.char_idx);
    annotations
}

#[derive(Debug)]
struct CachedVersion {
    latest: Option<String>,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<(String, String), CachedVersion>,
    in_flight: HashSet<(String, String)>,
    tool_unavailable: HashSet<String>,
}

impl CacheState {
    fn cached_latest(
        &mut self,
        plugin_id: &str,
        dependency: &str,
        now: Instant,
    ) -> Option<Option<String>> {
        let key = (plugin_id.to_string(), dependency.to_string());
        let entry = self.entries.get(&key)?;
        if now >= entry.expires_at {
            self.entries.remove(&key);
            return None;
        }
        Some(entry.latest.clone())
    }

    fn insert(
        &mut self,
        plugin_id: &str,
        dependency: String,
        latest: Option<String>,
        now: Instant,
    ) {
        let ttl = if latest.is_some() {
            SUCCESS_TTL
        } else {
            FAILURE_TTL
        };
        self.entries.insert(
            (plugin_id.to_string(), dependency),
            CachedVersion {
                latest,
                expires_at: now + ttl,
            },
        );
    }

    fn start_fetch(&mut self, plugin_id: &str, dependency: &str) -> bool {
        self.in_flight
            .insert((plugin_id.to_string(), dependency.to_string()))
    }

    fn finish_fetch(
        &mut self,
        plugin_id: &str,
        dependencies: &[String],
        results: HashMap<String, Option<String>>,
        now: Instant,
        cli_unavailable: bool,
    ) {
        if cli_unavailable {
            self.tool_unavailable.insert(plugin_id.to_string());
        }
        for dependency in dependencies {
            self.in_flight
                .remove(&(plugin_id.to_string(), dependency.clone()));
            let latest = results.get(dependency).cloned().flatten();
            self.insert(plugin_id, dependency.clone(), latest, now);
        }
    }

    fn tool_unavailable(&self, plugin_id: &str) -> bool {
        self.tool_unavailable.contains(plugin_id)
    }
}

static CACHE: LazyLock<Mutex<CacheState>> = LazyLock::new(|| Mutex::new(CacheState::default()));

fn clear_document_hints(editor: &mut Editor, doc_id: DocumentId) {
    let mut changed = false;
    if let Some(doc) = editor.documents.get_mut(&doc_id) {
        if !doc.dependency_hints.is_empty() {
            doc.dependency_hints.clear();
            changed = true;
        }
    }
    if changed {
        editor.needs_redraw = true;
    }
}

fn refresh_all_dependency_documents(editor: &mut Editor) {
    let docs: Vec<_> = editor
        .documents()
        .filter(|doc| is_supported_doc(doc))
        .map(Document::id)
        .collect();
    for doc in docs {
        refresh_document_hints(editor, doc);
    }
}

fn refresh_document_hints(editor: &mut Editor, doc_id: DocumentId) {
    if !editor.config().dependency_hints {
        clear_document_hints(editor, doc_id);
        return;
    }

    let (plugin, specs, dir) = {
        let Some(doc) = editor.documents.get(&doc_id) else {
            return;
        };
        let Some(plugin) = plugin_for_doc(doc) else {
            return;
        };
        let text = doc.text().to_string();
        let specs = plugin.parse_dependencies(&text);
        let dir = doc
            .path()
            .and_then(std::path::Path::parent)
            .map(PathBuf::from);
        (plugin.clone(), specs, dir)
    };
    let plugin_id = plugin.id();

    let now = Instant::now();
    let (cached, missing, skip_cli) = {
        let mut cache = CACHE.lock();
        let mut cached = HashMap::new();
        let mut missing = Vec::new();
        for spec in &specs {
            match cache.cached_latest(plugin_id, &spec.name, now) {
                Some(latest) => {
                    cached.insert(spec.name.clone(), latest);
                }
                None => {
                    if cache.start_fetch(plugin_id, &spec.name) {
                        missing.push(spec.name.clone());
                    }
                }
            }
        }
        (cached, missing, cache.tool_unavailable(plugin_id))
    };

    let annotations = build_annotations(plugin.as_ref(), &specs, |name| {
        cached.get(name).cloned().flatten()
    });
    if let Some(doc) = editor.documents.get_mut(&doc_id) {
        doc.dependency_hints = annotations;
    }
    editor.needs_redraw = true;

    if missing.is_empty() {
        return;
    }

    tokio::spawn(async move {
        let outcome = plugin.fetch(dir, missing.clone(), skip_cli).await;
        {
            let mut cache = CACHE.lock();
            cache.finish_fetch(
                plugin_id,
                &missing,
                outcome.versions,
                Instant::now(),
                outcome.cli_unavailable,
            );
        }
        crate::job::dispatch(move |editor, _| {
            refresh_all_dependency_documents(editor);
        })
        .await;
    });
}

#[derive(Default)]
pub(super) struct VersionHintsHandler {
    docs: HashSet<DocumentId>,
}

impl AsyncHook for VersionHintsHandler {
    type Event = VersionHintsEvent;

    fn handle_event(
        &mut self,
        event: Self::Event,
        _timeout: Option<tokio::time::Instant>,
    ) -> Option<tokio::time::Instant> {
        self.docs.insert(event.0);
        Some(tokio::time::Instant::now() + DOCUMENT_CHANGE_DEBOUNCE)
    }

    fn finish_debounce(&mut self) {
        let docs = std::mem::take(&mut self.docs);
        crate::job::dispatch_blocking(move |editor, _| {
            for doc in docs {
                refresh_document_hints(editor, doc);
            }
        });
    }
}

pub(super) fn register_hooks(handlers: &Handlers) {
    let tx = handlers.version_hints.clone();
    register_hook!(move |event: &mut DocumentDidOpen<'_>| {
        if event
            .editor
            .document(event.doc)
            .is_some_and(is_supported_doc)
        {
            send_blocking(&tx, VersionHintsEvent(event.doc));
        }
        Ok(())
    });

    let tx = handlers.version_hints.clone();
    register_hook!(move |event: &mut DocumentDidChange<'_>| {
        if !event.ghost_transaction && is_supported_doc(event.doc) {
            send_blocking(&tx, VersionHintsEvent(event.doc.id()));
        }
        Ok(())
    });

    let tx = handlers.version_hints.clone();
    register_hook!(move |event: &mut ConfigDidChange<'_>| {
        if event.old.dependency_hints == event.new.dependency_hints {
            return Ok(());
        }
        if !event.new.dependency_hints {
            let mut changed = false;
            for doc in event.editor.documents_mut() {
                if !doc.dependency_hints.is_empty() {
                    doc.dependency_hints.clear();
                    changed = true;
                }
            }
            if changed {
                event.editor.needs_redraw = true;
            }
        } else {
            let docs: Vec<_> = event
                .editor
                .documents()
                .filter(|doc| is_supported_doc(doc))
                .map(Document::id)
                .collect();
            for doc in docs {
                send_blocking(&tx, VersionHintsEvent(doc));
            }
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_expires_successes_after_ten_minutes_and_failures_sooner() {
        assert_eq!(SUCCESS_TTL, Duration::from_secs(10 * 60));
        assert_eq!(FAILURE_TTL, Duration::from_secs(60));
        let mut cache = CacheState::default();
        let now = Instant::now();
        cache.insert("go-mod", "example.com/a".into(), Some("v1.2.3".into()), now);
        cache.insert("go-mod", "example.com/b".into(), None, now);

        assert_eq!(
            cache.cached_latest(
                "go-mod",
                "example.com/a",
                now + SUCCESS_TTL - Duration::from_secs(1)
            ),
            Some(Some("v1.2.3".into()))
        );
        assert_eq!(
            cache.cached_latest(
                "go-mod",
                "example.com/a",
                now + SUCCESS_TTL + Duration::from_secs(1)
            ),
            None
        );
        assert_eq!(
            cache.cached_latest(
                "go-mod",
                "example.com/b",
                now + FAILURE_TTL - Duration::from_secs(1)
            ),
            Some(None)
        );
        assert_eq!(
            cache.cached_latest(
                "go-mod",
                "example.com/b",
                now + FAILURE_TTL + Duration::from_secs(1)
            ),
            None
        );
    }

    #[test]
    fn cache_deduplicates_in_flight_fetches_and_tracks_plugin_cli_state() {
        let mut cache = CacheState::default();
        assert!(cache.start_fetch("go-mod", "example.com/a"));
        assert!(!cache.start_fetch("go-mod", "example.com/a"));
        assert!(cache.start_fetch("cargo-toml", "example.com/a"));

        let mut results = HashMap::new();
        results.insert("example.com/a".into(), Some("v1.0.0".into()));
        cache.finish_fetch(
            "go-mod",
            &["example.com/a".into()],
            results,
            Instant::now(),
            false,
        );

        assert!(!cache
            .in_flight
            .contains(&("go-mod".into(), "example.com/a".into())));
        assert_eq!(
            cache.cached_latest("go-mod", "example.com/a", Instant::now()),
            Some(Some("v1.0.0".into()))
        );
        assert!(!cache.tool_unavailable("go-mod"));

        cache.finish_fetch(
            "cargo-toml",
            &["example.com/a".into()],
            HashMap::new(),
            Instant::now(),
            true,
        );
        assert!(cache.tool_unavailable("cargo-toml"));
    }
}
