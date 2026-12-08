use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use fs::Fs;
use gpui::{App, EntityId, Global, ReadGlobal, SharedString, Task};
use language::{BinaryStatus, LanguageLoader, LanguageMatcher, LanguageName};
use lsp::LanguageServerName;
use parking_lot::RwLock;
use std::any::{Any, TypeId};
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Extension;

#[derive(Default)]
struct GlobalExtensionHostProxy(Arc<ExtensionHostProxy>);

impl Global for GlobalExtensionHostProxy {}

/// Registration function for language model providers.
pub type LanguageModelProviderRegistration = Box<dyn FnOnce(&mut App) + Send>;

/// Where extensions hand their contributions to the rest of the editor.
///
/// Each kind of contribution, such as themes or language servers, is a trait. Any number of
/// receivers can register for a kind, and a call reaches all of them. New kinds need no change
/// here: register an `Arc<dyn YourProxy>` and read them back with [`Self::proxies`].
#[derive(Default)]
pub struct ExtensionHostProxy {
    proxies: RwLock<Vec<RegisteredProxy>>,
    next_registration: AtomicUsize,
}

struct RegisteredProxy {
    registration: usize,
    kind: TypeId,
    proxy: Box<dyn Any + Send + Sync>,
}

/// Removes a registered proxy when dropped, unless it was detached.
#[must_use = "dropping the registration removes the proxy"]
pub struct ProxyRegistration {
    host: Weak<ExtensionHostProxy>,
    registration: Option<usize>,
}

impl ProxyRegistration {
    /// Keeps the proxy registered for as long as the host lives.
    pub fn detach(mut self) {
        self.registration = None;
    }
}

impl Drop for ProxyRegistration {
    fn drop(&mut self) {
        if let Some(registration) = self.registration.take()
            && let Some(host) = self.host.upgrade()
        {
            host.proxies
                .write()
                .retain(|proxy| proxy.registration != registration);
        }
    }
}

impl ExtensionHostProxy {
    /// Returns the global [`ExtensionHostProxy`].
    pub fn global(cx: &App) -> Arc<Self> {
        GlobalExtensionHostProxy::global(cx).0.clone()
    }

    /// Returns the global [`ExtensionHostProxy`].
    ///
    /// Inserts a default [`ExtensionHostProxy`] if one does not yet exist.
    pub fn default_global(cx: &mut App) -> Arc<Self> {
        cx.default_global::<GlobalExtensionHostProxy>().0.clone()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a receiver for one kind of contribution, such as `dyn ExtensionThemeProxy`,
    /// until the returned registration is dropped.
    pub fn register<P: ?Sized + Send + Sync + 'static>(
        self: &Arc<Self>,
        proxy: Arc<P>,
    ) -> ProxyRegistration {
        let registration = self.next_registration.fetch_add(1, Ordering::Relaxed);
        self.proxies.write().push(RegisteredProxy {
            registration,
            kind: TypeId::of::<Arc<P>>(),
            proxy: Box::new(proxy),
        });
        ProxyRegistration {
            host: Arc::downgrade(self),
            registration: Some(registration),
        }
    }

    /// The receivers registered for one kind of contribution, in registration order.
    pub fn proxies<P: ?Sized + Send + Sync + 'static>(&self) -> Vec<Arc<P>> {
        self.proxies
            .read()
            .iter()
            .filter(|proxy| proxy.kind == TypeId::of::<Arc<P>>())
            .filter_map(|proxy| proxy.proxy.downcast_ref::<Arc<P>>().cloned())
            .collect()
    }

    fn add_permanently<P: ?Sized + Send + Sync + 'static>(&self, proxy: Arc<P>) {
        let registration = self.next_registration.fetch_add(1, Ordering::Relaxed);
        self.proxies.write().push(RegisteredProxy {
            registration,
            kind: TypeId::of::<Arc<P>>(),
            proxy: Box::new(proxy),
        });
    }

    pub fn register_theme_proxy(&self, proxy: impl ExtensionThemeProxy) {
        self.add_permanently::<dyn ExtensionThemeProxy>(Arc::new(proxy));
    }

    pub fn register_grammar_proxy(&self, proxy: impl ExtensionGrammarProxy) {
        self.add_permanently::<dyn ExtensionGrammarProxy>(Arc::new(proxy));
    }

    pub fn register_language_proxy(&self, proxy: impl ExtensionLanguageProxy) {
        self.add_permanently::<dyn ExtensionLanguageProxy>(Arc::new(proxy));
    }

    pub fn register_language_server_proxy(&self, proxy: impl ExtensionLanguageServerProxy) {
        self.add_permanently::<dyn ExtensionLanguageServerProxy>(Arc::new(proxy));
    }

    pub fn register_snippet_proxy(&self, proxy: impl ExtensionSnippetProxy) {
        self.add_permanently::<dyn ExtensionSnippetProxy>(Arc::new(proxy));
    }

    pub fn register_debug_adapter_proxy(&self, proxy: impl ExtensionDebugAdapterProviderProxy) {
        self.add_permanently::<dyn ExtensionDebugAdapterProviderProxy>(Arc::new(proxy));
    }

    pub fn register_language_model_provider_proxy(
        &self,
        proxy: impl ExtensionLanguageModelProviderProxy,
    ) {
        self.add_permanently::<dyn ExtensionLanguageModelProviderProxy>(Arc::new(proxy));
    }
}

impl ExtensionHostProxy {
    /// Queries and loads, which produce one answer, go to the first receiver of their kind;
    /// notifications reach every receiver.
    fn first<P: ?Sized + Send + Sync + 'static>(&self) -> Option<Arc<P>> {
        self.proxies::<P>().into_iter().next()
    }
}

pub trait ExtensionThemeProxy: Send + Sync + 'static {
    fn set_extensions_loaded(&self);

    fn list_theme_names(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<Vec<String>>>;

    fn remove_user_themes(&self, themes: Vec<SharedString>);

    fn load_user_theme(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<()>>;

    fn reload_current_theme(&self, cx: &mut App);

    fn list_icon_theme_names(
        &self,
        icon_theme_path: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<Vec<String>>>;

    fn remove_icon_themes(&self, icon_themes: Vec<SharedString>);

    fn load_icon_theme(
        &self,
        icon_theme_path: PathBuf,
        icons_root_dir: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<()>>;

    fn reload_current_icon_theme(&self, cx: &mut App);
}

impl ExtensionThemeProxy for ExtensionHostProxy {
    fn set_extensions_loaded(&self) {
        for proxy in self.proxies::<dyn ExtensionThemeProxy>() {
            proxy.set_extensions_loaded();
        }
    }

    fn list_theme_names(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<Vec<String>>> {
        let Some(proxy) = self.first::<dyn ExtensionThemeProxy>() else {
            return Task::ready(Ok(Vec::new()));
        };
        proxy.list_theme_names(theme_path, fs)
    }

    fn remove_user_themes(&self, themes: Vec<SharedString>) {
        for proxy in self.proxies::<dyn ExtensionThemeProxy>() {
            proxy.remove_user_themes(themes.clone());
        }
    }

    fn load_user_theme(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<()>> {
        let Some(proxy) = self.first::<dyn ExtensionThemeProxy>() else {
            return Task::ready(Ok(()));
        };
        proxy.load_user_theme(theme_path, fs)
    }

    fn reload_current_theme(&self, cx: &mut App) {
        for proxy in self.proxies::<dyn ExtensionThemeProxy>() {
            proxy.reload_current_theme(cx);
        }
    }

    fn list_icon_theme_names(
        &self,
        icon_theme_path: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<Vec<String>>> {
        let Some(proxy) = self.first::<dyn ExtensionThemeProxy>() else {
            return Task::ready(Ok(Vec::new()));
        };
        proxy.list_icon_theme_names(icon_theme_path, fs)
    }

    fn remove_icon_themes(&self, icon_themes: Vec<SharedString>) {
        for proxy in self.proxies::<dyn ExtensionThemeProxy>() {
            proxy.remove_icon_themes(icon_themes.clone());
        }
    }

    fn load_icon_theme(
        &self,
        icon_theme_path: PathBuf,
        icons_root_dir: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<()>> {
        let Some(proxy) = self.first::<dyn ExtensionThemeProxy>() else {
            return Task::ready(Ok(()));
        };
        proxy.load_icon_theme(icon_theme_path, icons_root_dir, fs)
    }

    fn reload_current_icon_theme(&self, cx: &mut App) {
        for proxy in self.proxies::<dyn ExtensionThemeProxy>() {
            proxy.reload_current_icon_theme(cx);
        }
    }
}

pub trait ExtensionGrammarProxy: Send + Sync + 'static {
    fn register_grammars(&self, grammars: Vec<(Arc<str>, PathBuf)>);
}

impl ExtensionGrammarProxy for ExtensionHostProxy {
    #[ztracing::instrument(skip_all)]
    fn register_grammars(&self, grammars: Vec<(Arc<str>, PathBuf)>) {
        for proxy in self.proxies::<dyn ExtensionGrammarProxy>() {
            proxy.register_grammars(grammars.clone());
        }
    }
}

pub trait ExtensionLanguageProxy: Send + Sync + 'static {
    fn register_language(
        &self,
        language: LanguageName,
        grammar: Option<Arc<str>>,
        matcher: Arc<LanguageMatcher>,
        hidden: bool,
        load: LanguageLoader,
    ) -> bool;

    fn is_language_registered(&self, language: &LanguageName) -> bool;

    fn remove_languages(
        &self,
        languages_to_remove: &[LanguageName],
        grammars_to_remove: &[Arc<str>],
    );
}

impl ExtensionLanguageProxy for ExtensionHostProxy {
    #[ztracing::instrument(skip_all, fields(lang = language.0.as_str()))]
    fn register_language(
        &self,
        language: LanguageName,
        grammar: Option<Arc<str>>,
        matcher: Arc<LanguageMatcher>,
        hidden: bool,
        load: LanguageLoader,
    ) -> bool {
        let mut registered = false;
        for proxy in self.proxies::<dyn ExtensionLanguageProxy>() {
            registered |= proxy.register_language(
                language.clone(),
                grammar.clone(),
                matcher.clone(),
                hidden,
                load.clone(),
            );
        }
        registered
    }

    fn is_language_registered(&self, language: &LanguageName) -> bool {
        self.proxies::<dyn ExtensionLanguageProxy>()
            .iter()
            .any(|proxy| proxy.is_language_registered(language))
    }

    fn remove_languages(
        &self,
        languages_to_remove: &[LanguageName],
        grammars_to_remove: &[Arc<str>],
    ) {
        for proxy in self.proxies::<dyn ExtensionLanguageProxy>() {
            proxy.remove_languages(languages_to_remove, grammars_to_remove);
        }
    }
}

pub trait ExtensionLanguageServerProxy: Send + Sync + 'static {
    fn register_language_server(
        &self,
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language: LanguageName,
    );

    fn remove_language_server(
        &self,
        language: &LanguageName,
        language_server_id: &LanguageServerName,
        cx: &mut App,
    ) -> Task<Result<()>>;

    fn update_language_server_status(
        &self,
        source: Option<EntityId>,
        language_server_id: LanguageServerName,
        status: BinaryStatus,
    );
}

impl ExtensionLanguageServerProxy for ExtensionHostProxy {
    fn register_language_server(
        &self,
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language: LanguageName,
    ) {
        for proxy in self.proxies::<dyn ExtensionLanguageServerProxy>() {
            proxy.register_language_server(
                extension.clone(),
                language_server_id.clone(),
                language.clone(),
            );
        }
    }

    fn remove_language_server(
        &self,
        language: &LanguageName,
        language_server_id: &LanguageServerName,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let Some(proxy) = self.first::<dyn ExtensionLanguageServerProxy>() else {
            return Task::ready(Ok(()));
        };
        proxy.remove_language_server(language, language_server_id, cx)
    }

    fn update_language_server_status(
        &self,
        source: Option<EntityId>,
        language_server_id: LanguageServerName,
        status: BinaryStatus,
    ) {
        for proxy in self.proxies::<dyn ExtensionLanguageServerProxy>() {
            proxy.update_language_server_status(source, language_server_id.clone(), status.clone());
        }
    }
}

pub trait ExtensionSnippetProxy: Send + Sync + 'static {
    fn register_snippet(&self, path: &PathBuf, snippet_contents: &str) -> Result<()>;
}

impl ExtensionSnippetProxy for ExtensionHostProxy {
    fn register_snippet(&self, path: &PathBuf, snippet_contents: &str) -> Result<()> {
        for proxy in self.proxies::<dyn ExtensionSnippetProxy>() {
            proxy.register_snippet(path, snippet_contents)?;
        }
        Ok(())
    }
}

pub trait ExtensionDebugAdapterProviderProxy: Send + Sync + 'static {
    fn register_debug_adapter(
        &self,
        extension: Arc<dyn Extension>,
        debug_adapter_name: Arc<str>,
        schema_path: &Path,
    );
    fn register_debug_locator(&self, extension: Arc<dyn Extension>, locator_name: Arc<str>);
    fn unregister_debug_adapter(&self, debug_adapter_name: Arc<str>);
    fn unregister_debug_locator(&self, locator_name: Arc<str>);
}

impl ExtensionDebugAdapterProviderProxy for ExtensionHostProxy {
    fn register_debug_adapter(
        &self,
        extension: Arc<dyn Extension>,
        debug_adapter_name: Arc<str>,
        schema_path: &Path,
    ) {
        for proxy in self.proxies::<dyn ExtensionDebugAdapterProviderProxy>() {
            proxy.register_debug_adapter(
                extension.clone(),
                debug_adapter_name.clone(),
                schema_path,
            );
        }
    }

    fn register_debug_locator(&self, extension: Arc<dyn Extension>, locator_name: Arc<str>) {
        for proxy in self.proxies::<dyn ExtensionDebugAdapterProviderProxy>() {
            proxy.register_debug_locator(extension.clone(), locator_name.clone());
        }
    }

    fn unregister_debug_adapter(&self, debug_adapter_name: Arc<str>) {
        for proxy in self.proxies::<dyn ExtensionDebugAdapterProviderProxy>() {
            proxy.unregister_debug_adapter(debug_adapter_name.clone());
        }
    }

    fn unregister_debug_locator(&self, locator_name: Arc<str>) {
        for proxy in self.proxies::<dyn ExtensionDebugAdapterProviderProxy>() {
            proxy.unregister_debug_locator(locator_name.clone());
        }
    }
}

pub trait ExtensionLanguageModelProviderProxy: Send + Sync + 'static {
    fn register_language_model_provider(
        &self,
        provider_id: Arc<str>,
        register_fn: LanguageModelProviderRegistration,
        cx: &mut App,
    );

    fn unregister_language_model_provider(&self, provider_id: Arc<str>, cx: &mut App);
}

impl ExtensionLanguageModelProviderProxy for ExtensionHostProxy {
    fn register_language_model_provider(
        &self,
        provider_id: Arc<str>,
        register_fn: LanguageModelProviderRegistration,
        cx: &mut App,
    ) {
        let Some(proxy) = self.first::<dyn ExtensionLanguageModelProviderProxy>() else {
            return;
        };
        proxy.register_language_model_provider(provider_id, register_fn, cx)
    }

    fn unregister_language_model_provider(&self, provider_id: Arc<str>, cx: &mut App) {
        for proxy in self.proxies::<dyn ExtensionLanguageModelProviderProxy>() {
            proxy.unregister_language_model_provider(provider_id.clone(), cx);
        }
    }
}

/// Receives what an extension adds to agent chats: its agent tools, slash commands, context
/// providers and ACP agents, which its manifest declares.
pub trait ExtensionAgentContributionProxy: Send + Sync + 'static {
    fn register_agent_contributions(
        &self,
        extension: Arc<dyn Extension>,
        extension_dir: PathBuf,
        cx: &mut App,
    );

    fn unregister_agent_contributions(&self, extension_id: Arc<str>, cx: &mut App);
}

impl ExtensionAgentContributionProxy for ExtensionHostProxy {
    fn register_agent_contributions(
        &self,
        extension: Arc<dyn Extension>,
        extension_dir: PathBuf,
        cx: &mut App,
    ) {
        for proxy in self.proxies::<dyn ExtensionAgentContributionProxy>() {
            proxy.register_agent_contributions(extension.clone(), extension_dir.clone(), cx);
        }
    }

    fn unregister_agent_contributions(&self, extension_id: Arc<str>, cx: &mut App) {
        for proxy in self.proxies::<dyn ExtensionAgentContributionProxy>() {
            proxy.unregister_agent_contributions(extension_id.clone(), cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct RecordingGrammarProxy(Mutex<Vec<Arc<str>>>);

    impl ExtensionGrammarProxy for Arc<RecordingGrammarProxy> {
        fn register_grammars(&self, grammars: Vec<(Arc<str>, PathBuf)>) {
            self.0
                .lock()
                .extend(grammars.into_iter().map(|(name, _)| name));
        }
    }

    fn grammar(name: &str) -> Vec<(Arc<str>, PathBuf)> {
        vec![(name.into(), PathBuf::from(name))]
    }

    #[test]
    fn every_registered_receiver_gets_contributions_until_its_registration_drops() {
        let host = Arc::new(ExtensionHostProxy::new());
        let first = Arc::new(RecordingGrammarProxy::default());
        let second = Arc::new(RecordingGrammarProxy::default());
        host.register_grammar_proxy(first.clone());
        let registration = host.register::<dyn ExtensionGrammarProxy>(Arc::new(second.clone()));

        host.register_grammars(grammar("rust"));
        assert_eq!(*first.0.lock(), [Arc::from("rust")]);
        assert_eq!(*second.0.lock(), [Arc::from("rust")]);

        drop(registration);
        host.register_grammars(grammar("toml"));
        assert_eq!(*first.0.lock(), [Arc::from("rust"), Arc::from("toml")]);
        assert_eq!(
            *second.0.lock(),
            [Arc::from("rust")],
            "a dropped registration receives nothing more"
        );
        assert_eq!(host.proxies::<dyn ExtensionGrammarProxy>().len(), 1);
    }

    #[test]
    fn detached_registrations_stay_and_kinds_are_kept_apart() {
        let host = Arc::new(ExtensionHostProxy::new());
        let grammars = Arc::new(RecordingGrammarProxy::default());
        host.register::<dyn ExtensionGrammarProxy>(Arc::new(grammars))
            .detach();
        assert_eq!(host.proxies::<dyn ExtensionGrammarProxy>().len(), 1);
        assert!(host.proxies::<dyn ExtensionSnippetProxy>().is_empty());
        assert!(
            host.register_snippet(&PathBuf::from("a.json"), "{}")
                .is_ok()
        );
    }
}
