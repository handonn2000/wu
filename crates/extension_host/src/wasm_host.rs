pub mod wit;

use crate::capability_granter::CapabilityGranter;
use crate::{ExtensionManifest, ExtensionSettings};
use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use dap::{DebugRequest, StartDebuggingRequestArgumentsRequest};
use extension::{
    CodeLabel, Command, Completion, DebugAdapterBinary, DebugTaskDefinition, ExtensionCapability,
    ExtensionHostProxy, KeyValueStoreDelegate, Symbol, WorktreeDelegate,
};
use fs::Fs;
use futures::future::LocalBoxFuture;
use futures::{
    Future, FutureExt, StreamExt as _,
    channel::{mpsc, oneshot},
    future::{AbortHandle, Abortable, BoxFuture},
    select_biased,
};
use gpui::{App, AsyncApp, BackgroundExecutor, EntityId, Task};
use http_client::HttpClient;
use language::LanguageName;
use lsp::LanguageServerName;
use moka::sync::Cache;
use node_runtime::NodeRuntime;
use release_channel::ReleaseChannel;
use semver::Version;
use settings::Settings;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, OnceLock},
    time::Duration,
};
use task::{DebugScenario, SpawnInTerminal, TaskTemplate, ZedDebugConfig};
use util::paths::SanitizedPath;
use wasmtime::{
    CacheStore, Engine, Store,
    component::{Component, ResourceTable},
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wit::Extension;

const EXTENSION_CALL_QUEUE_CAPACITY: usize = 32;
const EXTENSION_CALL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct WasmHost {
    engine: Engine,
    release_channel: ReleaseChannel,
    http_client: Arc<dyn HttpClient>,
    node_runtime: NodeRuntime,
    pub(crate) proxy: Arc<ExtensionHostProxy>,
    fs: Arc<dyn Fs>,
    pub work_dir: PathBuf,
    /// The capabilities granted to extensions running on the host.
    pub(crate) granted_capabilities: Vec<ExtensionCapability>,
    _main_thread_message_task: Task<()>,
    main_thread_message_tx: mpsc::UnboundedSender<MainThreadCall>,
}

#[derive(Clone)]
pub struct WasmExtension {
    tx: async_channel::Sender<ExtensionCall>,
    worker_abort: AbortHandle,
    executor: BackgroundExecutor,
    pub manifest: Arc<ExtensionManifest>,
    pub work_dir: Arc<Path>,
    #[allow(unused)]
    pub zed_api_version: Version,
    _task: Arc<Task<Result<(), gpui_tokio::JoinError>>>,
}

impl std::fmt::Debug for WasmExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WasmExtension")
            .field("id", &self.manifest.id)
            .field("zed_api_version", &self.zed_api_version)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl extension::Extension for WasmExtension {
    fn manifest(&self) -> Arc<ExtensionManifest> {
        self.manifest.clone()
    }

    fn work_dir(&self) -> Arc<Path> {
        self.work_dir.clone()
    }

    fn unload(&self) {
        self.tx.close();
        self.worker_abort.abort();
    }

    async fn language_server_command(
        &self,
        language_server_id: LanguageServerName,
        language_name: LanguageName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Command> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let command = extension
                    .call_language_server_command(
                        store,
                        &language_server_id,
                        &language_name,
                        resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;

                Ok(command.into())
            }
            .boxed()
        })
        .await?
    }

    async fn language_server_initialization_options(
        &self,
        language_server_id: LanguageServerName,
        language_name: LanguageName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let options = extension
                    .call_language_server_initialization_options(
                        store,
                        &language_server_id,
                        &language_name,
                        resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                anyhow::Ok(options)
            }
            .boxed()
        })
        .await?
    }

    async fn language_server_workspace_configuration(
        &self,
        language_server_id: LanguageServerName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let options = extension
                    .call_language_server_workspace_configuration(
                        store,
                        &language_server_id,
                        resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                anyhow::Ok(options)
            }
            .boxed()
        })
        .await?
    }

    async fn language_server_initialization_options_schema(
        &self,
        language_server_id: LanguageServerName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                extension
                    .call_language_server_initialization_options_schema(
                        store,
                        &language_server_id,
                        resource,
                    )
                    .await
            }
            .boxed()
        })
        .await?
        .map_err(anyhow::Error::from)
    }

    async fn language_server_workspace_configuration_schema(
        &self,
        language_server_id: LanguageServerName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                extension
                    .call_language_server_workspace_configuration_schema(
                        store,
                        &language_server_id,
                        resource,
                    )
                    .await
            }
            .boxed()
        })
        .await?
        .map_err(anyhow::Error::from)
    }

    async fn language_server_additional_initialization_options(
        &self,
        language_server_id: LanguageServerName,
        target_language_server_id: LanguageServerName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let options = extension
                    .call_language_server_additional_initialization_options(
                        store,
                        &language_server_id,
                        &target_language_server_id,
                        resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                anyhow::Ok(options)
            }
            .boxed()
        })
        .await?
    }

    async fn language_server_additional_workspace_configuration(
        &self,
        language_server_id: LanguageServerName,
        target_language_server_id: LanguageServerName,
        worktree: Arc<dyn WorktreeDelegate>,
        status_source: EntityId,
    ) -> Result<Option<String>> {
        self.call_with_language_server_status_source(status_source, move |extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let options = extension
                    .call_language_server_additional_workspace_configuration(
                        store,
                        &language_server_id,
                        &target_language_server_id,
                        resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                anyhow::Ok(options)
            }
            .boxed()
        })
        .await?
    }

    async fn labels_for_completions(
        &self,
        language_server_id: LanguageServerName,
        completions: Vec<Completion>,
    ) -> Result<Vec<Option<CodeLabel>>> {
        self.call(|extension, store| {
            async move {
                let labels = extension
                    .call_labels_for_completions(
                        store,
                        &language_server_id,
                        completions.into_iter().map(Into::into).collect(),
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;

                Ok(labels
                    .into_iter()
                    .map(|label| label.map(Into::into))
                    .collect())
            }
            .boxed()
        })
        .await?
    }

    async fn labels_for_symbols(
        &self,
        language_server_id: LanguageServerName,
        symbols: Vec<Symbol>,
    ) -> Result<Vec<Option<CodeLabel>>> {
        self.call(|extension, store| {
            async move {
                let labels = extension
                    .call_labels_for_symbols(
                        store,
                        &language_server_id,
                        symbols.into_iter().map(Into::into).collect(),
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;

                Ok(labels
                    .into_iter()
                    .map(|label| label.map(Into::into))
                    .collect())
            }
            .boxed()
        })
        .await?
    }

    async fn suggest_docs_packages(&self, provider: Arc<str>) -> Result<Vec<String>> {
        self.call(|extension, store| {
            async move {
                let packages = extension
                    .call_suggest_docs_packages(store, provider.as_ref())
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;

                Ok(packages)
            }
            .boxed()
        })
        .await?
    }

    async fn index_docs(
        &self,
        provider: Arc<str>,
        package_name: Arc<str>,
        kv_store: Arc<dyn KeyValueStoreDelegate>,
    ) -> Result<()> {
        self.call(|extension, store| {
            async move {
                let kv_store_resource = store.data_mut().table.push(kv_store)?;
                extension
                    .call_index_docs(
                        store,
                        provider.as_ref(),
                        package_name.as_ref(),
                        kv_store_resource,
                    )
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;

                anyhow::Ok(())
            }
            .boxed()
        })
        .await?
    }

    async fn get_dap_binary(
        &self,
        dap_name: Arc<str>,
        config: DebugTaskDefinition,
        user_installed_path: Option<PathBuf>,
        worktree: Arc<dyn WorktreeDelegate>,
    ) -> Result<DebugAdapterBinary> {
        self.call(|extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let dap_binary = extension
                    .call_get_dap_binary(store, dap_name, config, user_installed_path, resource)
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                let dap_binary = dap_binary.try_into()?;
                Ok(dap_binary)
            }
            .boxed()
        })
        .await?
    }
    async fn dap_request_kind(
        &self,
        dap_name: Arc<str>,
        config: serde_json::Value,
    ) -> Result<StartDebuggingRequestArgumentsRequest> {
        self.call(|extension, store| {
            async move {
                let kind = extension
                    .call_dap_request_kind(store, dap_name, config)
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                Ok(kind.into())
            }
            .boxed()
        })
        .await?
    }

    async fn dap_config_to_scenario(&self, config: ZedDebugConfig) -> Result<DebugScenario> {
        self.call(|extension, store| {
            async move {
                let kind = extension
                    .call_dap_config_to_scenario(store, config)
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                Ok(kind)
            }
            .boxed()
        })
        .await?
    }

    async fn dap_locator_create_scenario(
        &self,
        locator_name: String,
        build_config_template: TaskTemplate,
        resolved_label: String,
        debug_adapter_name: String,
    ) -> Result<Option<DebugScenario>> {
        self.call(|extension, store| {
            async move {
                extension
                    .call_dap_locator_create_scenario(
                        store,
                        locator_name,
                        build_config_template,
                        resolved_label,
                        debug_adapter_name,
                    )
                    .await
            }
            .boxed()
        })
        .await?
        .map_err(anyhow::Error::from)
    }
    async fn run_dap_locator(
        &self,
        locator_name: String,
        config: SpawnInTerminal,
    ) -> Result<DebugRequest> {
        self.call(|extension, store| {
            async move {
                extension
                    .call_run_dap_locator(store, locator_name, config)
                    .await?
                    .map_err(|err| store.data().extension_error(err))
            }
            .boxed()
        })
        .await?
    }

    async fn run_agent_tool(
        &self,
        tool_name: Arc<str>,
        input: String,
        working_directory: String,
    ) -> Result<String> {
        self.call(|extension, store| {
            async move {
                extension
                    .call_run_agent_tool(store, &tool_name, &input, working_directory)
                    .await?
                    .map_err(|err| store.data().extension_error(err))
            }
            .boxed()
        })
        .await?
    }

    async fn run_slash_command(
        &self,
        command_name: Arc<str>,
        arguments: String,
        worktree: Option<Arc<dyn WorktreeDelegate>>,
    ) -> Result<String> {
        self.call(|extension, store| {
            async move {
                let resource = match worktree {
                    Some(worktree) => Some(store.data_mut().table.push(worktree)?),
                    None => None,
                };
                extension
                    .call_run_slash_command(store, &command_name, &arguments, resource)
                    .await?
                    .map_err(|err| store.data().extension_error(err))
            }
            .boxed()
        })
        .await?
    }

    async fn context_items(
        &self,
        provider_name: Arc<str>,
        query: String,
        worktree: Arc<dyn WorktreeDelegate>,
    ) -> Result<Vec<extension::AgentContextItem>> {
        self.call(|extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                extension
                    .call_context_items(store, &provider_name, &query, resource)
                    .await?
                    .map_err(|err| store.data().extension_error(err))
            }
            .boxed()
        })
        .await?
    }

    async fn context_item_text(
        &self,
        provider_name: Arc<str>,
        item_id: String,
        worktree: Arc<dyn WorktreeDelegate>,
    ) -> Result<String> {
        self.call(|extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                extension
                    .call_context_item_text(store, &provider_name, &item_id, resource)
                    .await?
                    .map_err(|err| store.data().extension_error(err))
            }
            .boxed()
        })
        .await?
    }

    async fn acp_agent_command(
        &self,
        agent_id: Arc<str>,
        worktree: Arc<dyn WorktreeDelegate>,
    ) -> Result<extension::Command> {
        self.call(|extension, store| {
            async move {
                let resource = store.data_mut().table.push(worktree)?;
                let command = extension
                    .call_acp_agent_command(store, &agent_id, resource)
                    .await?
                    .map_err(|err| store.data().extension_error(err))?;
                store
                    .data()
                    .capability_granter
                    .grant_acp_launch(&command.command, &command.args)?;
                anyhow::ensure!(
                    command.env.is_empty(),
                    "extension ACP agents cannot set the host process environment"
                );
                Ok(command.into())
            }
            .boxed()
        })
        .await?
    }
}

pub struct WasmState {
    manifest: Arc<ExtensionManifest>,
    pub table: ResourceTable,
    ctx: WasiCtx,
    pub host: Arc<WasmHost>,
    pub(crate) capability_granter: CapabilityGranter,
    pub(crate) language_server_status_source: Option<gpui::EntityId>,
}

type MainThreadCall = Box<dyn Send + for<'a> FnOnce(&'a mut AsyncApp) -> LocalBoxFuture<'a, ()>>;

type ExtensionInstance = (Extension, Store<WasmState>);
type ExtensionCall = Box<
    dyn Send
        + for<'a> FnOnce(&'a mut Option<ExtensionInstance>, &'a ExtensionRuntime) -> BoxFuture<'a, ()>,
>;

struct ExtensionRuntime {
    host: Arc<WasmHost>,
    manifest: Arc<ExtensionManifest>,
    api_version: Version,
    component: Component,
    executor: BackgroundExecutor,
}

impl ExtensionRuntime {
    async fn instantiate(&self) -> Result<ExtensionInstance> {
        let mut store = Store::new(
            &self.host.engine,
            WasmState {
                ctx: self.host.build_wasi_ctx(&self.manifest).await?,
                manifest: self.manifest.clone(),
                table: ResourceTable::new(),
                host: self.host.clone(),
                capability_granter: CapabilityGranter::new(
                    self.host.granted_capabilities.clone(),
                    self.manifest.clone(),
                ),
                language_server_status_source: None,
            },
        );
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);

        let extension = Extension::instantiate_async(
            &self.executor,
            &mut store,
            self.host.release_channel,
            self.api_version.clone(),
            &self.component,
        )
        .await?;
        extension
            .call_init_extension(&mut store)
            .await
            .map_err(anyhow::Error::from)
            .context("failed to initialize wasm extension")?;
        Ok((extension, store))
    }

    async fn serve(
        self,
        mut instance: Option<ExtensionInstance>,
        receiver: &async_channel::Receiver<ExtensionCall>,
    ) {
        while let Ok(call) = receiver.recv().await {
            if receiver.is_closed() {
                break;
            }
            call(&mut instance, &self).await;
        }
    }
}

fn wasm_engine(executor: &BackgroundExecutor) -> wasmtime::Engine {
    static WASM_ENGINE: OnceLock<wasmtime::Engine> = OnceLock::new();
    WASM_ENGINE
        .get_or_init(|| {
            let mut config = wasmtime::Config::new();
            config.wasm_component_model(true);
            config
                .enable_incremental_compilation(cache_store())
                .unwrap();
            // Async support introduces the issue that extension execution happens during `Future::poll`,
            // which could block an async thread.
            // https://docs.rs/wasmtime/latest/wasmtime/struct.Config.html#execution-in-poll
            //
            // Epoch interruption is a lightweight mechanism to allow the extensions to yield control
            // back to the executor at regular intervals.
            config.epoch_interruption(true);

            let engine = wasmtime::Engine::new(&config).unwrap();

            // It might be safer to do this on a non-async thread to make sure it makes progress
            // regardless of if extensions are blocking.
            // However, due to our current setup, this isn't a likely occurrence and we'd rather
            // not have a dedicated thread just for this. If it becomes an issue, we can consider
            // creating a separate thread for epoch interruption.
            let engine_ref = engine.weak();
            let executor2 = executor.clone();
            executor
                .spawn(async move {
                    // Somewhat arbitrary interval, as it isn't a guaranteed interval.
                    // But this is a rough upper bound for how long the extension execution can block on
                    // `Future::poll`.
                    const EPOCH_INTERVAL: Duration = Duration::from_millis(100);
                    loop {
                        executor2.timer(EPOCH_INTERVAL).await;
                        // Exit the loop and thread once the engine is dropped.
                        let Some(engine) = engine_ref.upgrade() else {
                            break;
                        };
                        engine.increment_epoch();
                    }
                })
                .detach();

            engine
        })
        .clone()
}

fn cache_store() -> Arc<IncrementalCompilationCache> {
    static CACHE_STORE: LazyLock<Arc<IncrementalCompilationCache>> =
        LazyLock::new(|| Arc::new(IncrementalCompilationCache::new()));
    CACHE_STORE.clone()
}

impl WasmHost {
    pub fn new(
        fs: Arc<dyn Fs>,
        http_client: Arc<dyn HttpClient>,
        node_runtime: NodeRuntime,
        proxy: Arc<ExtensionHostProxy>,
        work_dir: PathBuf,
        cx: &mut App,
    ) -> Arc<Self> {
        let (tx, mut rx) = mpsc::unbounded::<MainThreadCall>();
        let task = cx.spawn(async move |cx| {
            while let Some(message) = rx.next().await {
                message(cx).await;
            }
        });

        let extension_settings = ExtensionSettings::get_global(cx);

        Arc::new(Self {
            engine: wasm_engine(cx.background_executor()),
            fs,
            work_dir,
            http_client,
            node_runtime,
            proxy,
            release_channel: ReleaseChannel::global(cx),
            granted_capabilities: extension_settings.granted_capabilities.clone(),
            _main_thread_message_task: task,
            main_thread_message_tx: tx,
        })
    }

    pub fn load_extension(
        self: &Arc<Self>,
        wasm_bytes: Vec<u8>,
        manifest: &Arc<ExtensionManifest>,
        cx: &AsyncApp,
    ) -> Task<Result<WasmExtension>> {
        let this = self.clone();
        let manifest = manifest.clone();
        let executor = cx.background_executor().clone();

        // Parse version and compile component on gpui's background executor.
        // These are cpu-bound operations that don't require a tokio runtime.
        let compile_task = {
            let manifest_id = manifest.id.clone();
            let engine = this.engine.clone();

            executor.spawn(async move {
                let zed_api_version = parse_wasm_extension_version(&manifest_id, &wasm_bytes)?;
                let component = Component::from_binary(&engine, &wasm_bytes)
                    .map_err(anyhow::Error::from)
                    .context("failed to compile wasm component")?;

                anyhow::Ok((zed_api_version, component))
            })
        };

        cx.spawn(async move |cx| {
            let (zed_api_version, component) = compile_task.await?;
            let work_dir = this.work_dir.join(manifest.id.as_ref()).into();
            let runtime = ExtensionRuntime {
                host: this,
                manifest: manifest.clone(),
                api_version: zed_api_version.clone(),
                component,
                executor: executor.clone(),
            };
            // wasmtime_wasi uses Tokio for I/O during both initialization and calls.
            let init = gpui_tokio::Tokio::spawn(cx, async move {
                let instance = runtime.instantiate().await?;
                Ok::<_, anyhow::Error>((runtime, instance))
            })
            .fuse();
            let timeout = executor.timer(EXTENSION_CALL_TIMEOUT).fuse();
            futures::pin_mut!(init, timeout);
            let (runtime, instance) = select_biased! {
                result = init => result??,
                _ = timeout => bail!("WASM extension {} timed out during initialization", manifest.id),
            };

            let (tx, receiver) = async_channel::bounded(EXTENSION_CALL_QUEUE_CAPACITY);
            let (worker_abort, worker_registration) = AbortHandle::new_pair();
            let task = Arc::new(gpui_tokio::Tokio::spawn(cx, async move {
                match Abortable::new(runtime.serve(Some(instance), &receiver), worker_registration).await {
                    Ok(()) | Err(futures::future::Aborted) => {}
                }
                receiver.close();
                while let Ok(call) = receiver.try_recv() {
                    drop(call);
                }
            }));

            Ok(WasmExtension {
                manifest,
                work_dir,
                tx,
                worker_abort,
                executor,
                zed_api_version,
                _task: task,
            })
        })
    }

    async fn build_wasi_ctx(&self, manifest: &Arc<ExtensionManifest>) -> Result<WasiCtx> {
        let extension_work_dir = self.work_dir.join(manifest.id.as_ref());
        self.fs
            .create_dir(&extension_work_dir)
            .await
            .context("failed to create extension work dir")?;

        let permissions = wasmtime_wasi::FsPerms::ReadWrite;
        let path = SanitizedPath::new(&extension_work_dir).to_string();
        #[cfg(target_os = "windows")]
        let path = path.replace('\\', "/");

        let mut ctx = WasiCtxBuilder::new();
        ctx.inherit_stdio()
            .env("PWD", &path)
            .env("RUST_BACKTRACE", "full");

        ctx.preopened_dir(&path, ".", permissions)?;
        ctx.preopened_dir(&path, &path, permissions)?;

        Ok(ctx.build())
    }

    pub async fn writeable_path_from_extension(
        &self,
        id: &Arc<str>,
        path: &Path,
    ) -> Result<PathBuf> {
        let canonical_work_dir = self
            .fs
            .canonicalize(&self.work_dir)
            .await
            .with_context(|| format!("canonicalizing work dir {:?}", self.work_dir))?;
        let extension_work_dir = canonical_work_dir.join(id.as_ref());

        let absolute = if path.is_relative() {
            extension_work_dir.join(path)
        } else {
            path.to_path_buf()
        };

        let normalized = util::paths::normalize_lexically(&absolute)
            .map_err(|_| anyhow!("path {path:?} escapes its parent"))?;

        // Canonicalize the nearest existing ancestor to resolve any symlinks
        // in the on-disk portion of the path. Components beyond that ancestor
        // are re-appended, which lets this work for destinations that don't
        // exist yet (e.g. nested directories created by tar extraction).
        let mut existing = normalized.as_path();
        let mut tail_components = Vec::new();
        let canonical_prefix = loop {
            match self.fs.canonicalize(existing).await {
                Ok(canonical) => break canonical,
                Err(_) => {
                    if let Some(file_name) = existing.file_name() {
                        tail_components.push(file_name.to_owned());
                    }
                    existing = existing
                        .parent()
                        .context(format!("cannot resolve path {path:?}"))?;
                }
            }
        };

        let mut resolved = canonical_prefix;
        for component in tail_components.into_iter().rev() {
            resolved.push(component);
        }

        anyhow::ensure!(
            resolved.starts_with(&extension_work_dir),
            "cannot write to path {resolved:?}",
        );
        Ok(resolved)
    }
}

pub fn parse_wasm_extension_version(extension_id: &str, wasm_bytes: &[u8]) -> Result<Version> {
    let mut version = None;

    for part in wasmparser::Parser::new(0).parse_all(wasm_bytes) {
        if let wasmparser::Payload::CustomSection(s) =
            part.context("error parsing wasm extension")?
            && s.name() == "zed:api-version"
        {
            version = parse_wasm_extension_version_custom_section(s.data());
            if version.is_none() {
                bail!(
                    "extension {} has invalid zed:api-version section: {:?}",
                    extension_id,
                    s.data()
                );
            }
        }
    }

    // The reason we wait until we're done parsing all of the Wasm bytes to return the version
    // is to work around a panic that can happen inside of Wasmtime when the bytes are invalid.
    //
    // By parsing the entirety of the Wasm bytes before we return, we're able to detect this problem
    // earlier as an `Err` rather than as a panic.
    version.with_context(|| format!("extension {extension_id} has no zed:api-version section"))
}

fn parse_wasm_extension_version_custom_section(data: &[u8]) -> Option<Version> {
    if data.len() == 6 {
        Some(Version::new(
            u16::from_be_bytes([data[0], data[1]]) as _,
            u16::from_be_bytes([data[2], data[3]]) as _,
            u16::from_be_bytes([data[4], data[5]]) as _,
        ))
    } else {
        None
    }
}

impl WasmExtension {
    pub async fn load(
        extension_dir: &Path,
        manifest: &Arc<ExtensionManifest>,
        wasm_host: Arc<WasmHost>,
        cx: &AsyncApp,
    ) -> Result<Self> {
        let path = extension_dir.join("extension.wasm");

        let mut wasm_file = wasm_host
            .fs
            .open_sync(&path)
            .await
            .context(format!("opening wasm file, path: {path:?}"))?;

        let mut wasm_bytes = Vec::new();
        wasm_file
            .read_to_end(&mut wasm_bytes)
            .context(format!("reading wasm file, path: {path:?}"))?;

        wasm_host
            .load_extension(wasm_bytes, manifest, cx)
            .await
            .with_context(|| format!("loading wasm extension: {}", manifest.id))
    }

    async fn call_with_language_server_status_source<T, Fn>(
        &self,
        source: EntityId,
        f: Fn,
    ) -> Result<T>
    where
        T: 'static + Send,
        Fn: 'static
            + Send
            + for<'a> FnOnce(&'a mut Extension, &'a mut Store<WasmState>) -> BoxFuture<'a, T>,
    {
        self.call(move |extension, store| {
            async move {
                debug_assert!(store.data().language_server_status_source.is_none());

                // The installation-status WIT methods do not receive a worktree, so expose the
                // source through WasmState for the duration of this serialized extension call.
                // Clear it before returning so failed calls cannot affect the next invocation.
                store.data_mut().language_server_status_source = Some(source);
                let result = f(extension, store).await;
                store.data_mut().language_server_status_source = None;
                result
            }
            .boxed()
        })
        .await
    }

    pub async fn call<T, Fn>(&self, f: Fn) -> Result<T>
    where
        T: 'static + Send,
        Fn: 'static
            + Send
            + for<'a> FnOnce(&'a mut Extension, &'a mut Store<WasmState>) -> BoxFuture<'a, T>,
    {
        let (return_tx, return_rx) = oneshot::channel();
        let call: ExtensionCall = Box::new(move |instance, runtime| {
            async move {
                let mut return_tx = return_tx;
                if return_tx.is_canceled() {
                    return;
                }
                let result = {
                    let invoke = async {
                        let (extension, store) = match instance {
                            Some(instance) => instance,
                            None => instance.insert(runtime.instantiate().await?),
                        };
                        Ok::<_, anyhow::Error>(f(extension, store).await)
                    };
                    run_until_call_cancelled(&mut return_tx, invoke).await
                };
                if let Some(result) = result {
                    // The receiver can finish cancellation after the guest returns.
                    drop(return_tx.send(result));
                } else {
                    // Interrupting a guest can leave the component unable to accept another call.
                    // Instantiate a fresh guest on demand, while preserving its on-disk data.
                    *instance = None;
                }
            }
            .boxed()
        });
        match self.tx.try_send(call) {
            Ok(()) => {}
            Err(async_channel::TrySendError::Full(_)) => {
                bail!(
                    "WASM extension {} has too many pending calls",
                    self.manifest.id
                );
            }
            Err(async_channel::TrySendError::Closed(_)) => {
                bail!("WASM extension {} is no longer running", self.manifest.id);
            }
        }
        let response = return_rx.fuse();
        let timeout = self.executor.timer(EXTENSION_CALL_TIMEOUT).fuse();
        futures::pin_mut!(response, timeout);
        select_biased! {
            result = response => result.with_context(|| {
                format!("WASM extension {} stopped before the call completed", self.manifest.id)
            })?,
            _ = timeout => bail!("WASM extension {} call timed out", self.manifest.id),
        }
    }
}

async fn run_until_call_cancelled<T>(
    response: &mut oneshot::Sender<T>,
    call: impl Future<Output = T>,
) -> Option<T> {
    let cancelled = response.cancellation().fuse();
    let call = call.fuse();
    futures::pin_mut!(cancelled, call);
    select_biased! {
        _ = cancelled => None,
        result = call => Some(result),
    }
}

impl WasmState {
    fn on_main_thread<T, Fn>(&self, f: Fn) -> impl 'static + Future<Output = T>
    where
        T: 'static + Send,
        Fn: 'static + Send + for<'a> FnOnce(&'a mut AsyncApp) -> LocalBoxFuture<'a, T>,
    {
        let (return_tx, return_rx) = oneshot::channel();
        self.host
            .main_thread_message_tx
            .clone()
            .unbounded_send(Box::new(move |cx| {
                async move {
                    let mut return_tx = return_tx;
                    if let Some(result) =
                        run_until_call_cancelled(&mut return_tx, async move { f(cx).await }).await
                    {
                        drop(return_tx.send(result));
                    }
                }
                .boxed_local()
            }))
            .unwrap_or_else(|_| {
                panic!(
                    "main thread message channel should not be closed yet, extension {} (id {})",
                    self.manifest.name, self.manifest.id,
                )
            });
        let name = self.manifest.name.clone();
        let id = self.manifest.id.clone();
        async move {
            return_rx.await.unwrap_or_else(|_| {
                panic!("main thread message channel, extension {name} (id {id})")
            })
        }
    }

    fn work_dir(&self) -> PathBuf {
        self.host.work_dir.join(self.manifest.id.as_ref())
    }

    fn extension_error(&self, message: String) -> anyhow::Error {
        anyhow!(
            "from extension \"{}\" version {}: {}",
            self.manifest.name,
            self.manifest.version,
            message
        )
    }
}

impl wasmtime::component::HasData for WasmState {
    type Data<'a> = &'a mut WasmState;
}

impl WasiView for WasmState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

/// Wrapper around a mini-moka bounded cache for storing incremental compilation artifacts.
/// Since wasm modules have many similar elements, this can save us a lot of work at the
/// cost of a small memory footprint. However, we don't want this to be unbounded, so we use
/// a LFU/LRU cache to evict less used cache entries.
#[derive(Debug)]
struct IncrementalCompilationCache {
    cache: Cache<Vec<u8>, Vec<u8>>,
}

impl IncrementalCompilationCache {
    fn new() -> Self {
        let cache = Cache::builder()
            // Cap this at 32 MB for now. Our extensions turn into roughly 512kb in the cache,
            // which means we could store 64 completely novel extensions in the cache, but in
            // practice we will more than that, which is more than enough for our use case.
            .max_capacity(32 * 1024 * 1024)
            .weigher(|k: &Vec<u8>, v: &Vec<u8>| (k.len() + v.len()).try_into().unwrap_or(u32::MAX))
            .build();
        Self { cache }
    }
}

impl CacheStore for IncrementalCompilationCache {
    fn get(&self, key: &[u8]) -> Option<Cow<'_, [u8]>> {
        self.cache.get(key).map(|v| v.into())
    }

    fn insert(&self, key: &[u8], value: Vec<u8>) -> bool {
        self.cache.insert(key.to_vec(), value);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use http_client::FakeHttpClient;
    use node_runtime::NodeRuntime;
    use serde_json::json;
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            extension::init(cx);
            gpui_tokio::init(cx);
        });
    }

    #[test]
    fn abandoned_request_drops_running_call() {
        let (mut response, receiver) = oneshot::channel::<()>();
        let (call_lifetime, call_finished) = oneshot::channel::<()>();
        let started = std::cell::Cell::new(false);
        let call_started = &started;
        let call = async move {
            call_started.set(true);
            let _call_lifetime = call_lifetime;
            futures::future::pending::<()>().await;
        };
        let mut request = std::pin::pin!(run_until_call_cancelled(&mut response, call));
        assert_eq!(request.as_mut().now_or_never(), None);
        assert!(started.get());

        drop(receiver);
        assert_eq!(request.as_mut().now_or_never(), Some(None));
        assert!(matches!(call_finished.now_or_never(), Some(Err(_))));
    }

    #[test]
    fn abandoned_request_never_polls_queued_call() {
        let (mut response, receiver) = oneshot::channel::<()>();
        drop(receiver);
        let polled = std::cell::Cell::new(false);
        let call = async { polled.set(true) };
        assert_eq!(
            run_until_call_cancelled(&mut response, call).now_or_never(),
            Some(None)
        );
        assert!(!polled.get());
    }

    #[gpui::test]
    async fn test_writeable_path_rejects_escape_attempts(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/work",
            json!({
                "test-extension": {
                    "legit.txt": "legitimate content"
                }
            }),
        )
        .await;
        fs.insert_tree("/outside", json!({ "secret.txt": "sensitive data" }))
            .await;
        fs.insert_symlink("/work/test-extension/escape", PathBuf::from("/outside"))
            .await;

        let host = cx.update(|cx| {
            WasmHost::new(
                fs.clone(),
                FakeHttpClient::with_200_response(),
                NodeRuntime::unavailable(),
                Arc::new(ExtensionHostProxy::default()),
                PathBuf::from("/work"),
                cx,
            )
        });

        let extension_id: Arc<str> = "test-extension".into();

        // A path traversing through a symlink that points outside the work dir
        // must be rejected. Canonicalization resolves the symlink before the
        // prefix check, so this is caught.
        let result = host
            .writeable_path_from_extension(
                &extension_id,
                Path::new("/work/test-extension/escape/secret.txt"),
            )
            .await;
        assert!(
            result.is_err(),
            "symlink escape should be rejected, but got: {result:?}",
        );

        // A path using `..` to escape the extension work dir must be rejected.
        let result = host
            .writeable_path_from_extension(
                &extension_id,
                Path::new("/work/test-extension/../../outside/secret.txt"),
            )
            .await;
        assert!(
            result.is_err(),
            "parent traversal escape should be rejected, but got: {result:?}",
        );

        // A legitimate path within the extension work dir should succeed.
        let result = host
            .writeable_path_from_extension(
                &extension_id,
                Path::new("/work/test-extension/legit.txt"),
            )
            .await;
        assert!(
            result.is_ok(),
            "legitimate path should be accepted, but got: {result:?}",
        );

        // A relative path with non-existent intermediate directories should
        // succeed, mirroring the integration test pattern where an extension
        // downloads a tar to e.g. "gleam-v1.2.3" (creating the directory)
        // and then references "gleam-v1.2.3/gleam" inside it.
        let result = host
            .writeable_path_from_extension(&extension_id, Path::new("new-dir/nested/binary"))
            .await;
        assert!(
            result.is_ok(),
            "relative path with non-existent parents should be accepted, but got: {result:?}",
        );

        // A symlink deeper than the immediate parent must still be caught.
        // Here "escape" is a symlink to /outside, so "escape/deep/file.txt"
        // has multiple non-existent components beyond the symlink.
        let result = host
            .writeable_path_from_extension(&extension_id, Path::new("escape/deep/nested/file.txt"))
            .await;
        assert!(
            result.is_err(),
            "symlink escape through deep non-existent path should be rejected, but got: {result:?}",
        );
    }
}
