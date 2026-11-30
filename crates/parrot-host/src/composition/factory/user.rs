//! User-session ownership over the retained storage lease and runtime registry.
use super::super::{
    agents::CallerSignal,
    protocol::{self, HostedSession, HostedSessionFactory, RpcCode, RpcError, SessionEventStream},
};
use crate::composition::classifier::SafetyClassifierSetting;
use parrot_domain::contracts::safety::CommandClassifierResolver;
use parrot_domain::{
    contracts::{
        async_ops::{BoxFuture, Cancellation, Clock, OperationError},
        events::EventSubscription,
        security::{RestrictableAccessSnapshot, SecurityProvider},
        storage::Committed,
    },
    protocol::messages::parrot as wire,
    values::{
        accounting::RetainedAgentBudget,
        agent_state::{TaskGraphMigrationSnapshot, TaskMigrationDisposition},
        context::ContextSize,
        identifiers::Identifier,
        lineage::{AgentDirectoryLineage, AgentLineageRecord},
        project_workspace::ProjectWorkspace,
        tools::WriteTargetKind,
    },
};
use parrot_foundation::{paths::UserSessionResources, template_catalog::PromptTemplateCatalog};
use parrot_mcp::McpServerManager;
use parrot_provider::routing::{
    aliases::{ModelRouter, ResolvedModelSelection},
    configuration::{CoordinatorError, Result as ConfigurationResult},
};
use parrot_runtime::{
    agent_turn::{
        engine::RuntimeBackend,
        lifecycle::{
            AgentSession, DrainBackend, DrainState, IncomingActivity, Signal, StartupActivation,
        },
        services::{SelectionSource, TurnSkills},
    },
    children::{
        AgentIdentity, AgentRegistry, AgentStateFiles, AgentStatePreparer, ChildDiagnostic,
        ChildDiagnostics, ChildResult, CompletionDelivery, HistoryPreparer, IdGenerator,
        PolicyLineage, PreparedScope, RegistryConfig, Scope, ScopeConfig, ScopeFactory,
        SelectionCell,
    },
    event_broker::{EventBroker, Subscription},
    interactions::{
        AgentAskBroker, CommandTarget, InteractionDiagnostics, InteractionError, PermissionBroker,
        PermissionTargetDescription, PermissionTargetDescriptionKind,
        PermissionTargetDescriptionScope, QuestionBroker, map_pending_permission,
    },
    output_schema::{OutputSchema, OutputSchemaGate},
    plan_mode::{
        ModeCompletionOutcome, ModeRegistry, ModeWorkflowFactory, RetainedModePolicyMaterializer,
        SessionMode, UserSessionModes,
    },
    prompt_assembly::{
        AgentSkills, PromptResult, SkillCatalog, SkillMetadata, SkillSnapshot, StandingInstruction,
    },
    task_scheduler::{TaskConcurrencyBudget, TaskScheduler},
};
use parrot_storage::{
    conversation::{AgentHistoryView, ConversationRepository, HistoryProjection},
    diagnostics::{DiagnosticEvent, DiagnosticSeverity, statistics::UserSessionStatistics},
    events::{Admission, ConversationPart, NeverCancelled},
    history_files::AgentHistoryFile,
    ownership::{
        OpenedSession, SessionInitialization, SessionModelSelection, SessionResourceLease,
        SessionStoreError, StoredUserSession, StoredUserSessionFactory,
    },
};
use parrot_tools_process::permission::WriteTarget;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

pub type RuntimeSession<S> = AgentSession<RuntimeBackend<S>>;
pub type ScopeBinder<S> = Arc<dyn Fn(&Arc<Scope<S>>) -> ChildResult<()> + Send + Sync>;
type RuntimeTaskScheduler<S> =
    TaskScheduler<S, parrot_tools::task_artifacts::TaskArtifactParserAdapter>;
/// Observes saved events loaded during session initialization, keyed by user session.
pub type SessionEventLoadProgress = Arc<dyn Fn(&str, usize) + Send + Sync>;

pub struct AgentFactoryParts<S: RestrictableAccessSnapshot + 'static> {
    pub factory: Arc<dyn ScopeFactory<S>>,
    pub bind: ScopeBinder<S>,
}
pub trait AgentFactorySource<S: RestrictableAccessSnapshot + 'static>: Send + Sync {
    fn create(&self, services: Arc<UserServices<S>>) -> protocol::Result<AgentFactoryParts<S>>;
}

/// A user catalog is shared, while each agent gets the real turn-local AgentSkills.
pub trait UserSkills<S: RestrictableAccessSnapshot + 'static>: Send + Sync {
    fn refresh<'a>(
        &'a self,
        security: &'a S,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillSnapshot>>;
    fn configure<'a>(
        &'a self,
        security: &'a S,
        path: &'a str,
        enabled: bool,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillMetadata>>;
    fn new_agent(
        &self,
        selection: Arc<dyn SelectionSource<S>>,
    ) -> BoxFuture<'_, PromptResult<AgentSkillBindings>>;
}
pub struct AgentSkillBindings {
    pub skills: Arc<dyn TurnSkills>,
    pub prompt: Arc<dyn parrot_runtime::prompt_assembly::SystemPromptProvider>,
}

pub struct UserServices<S: RestrictableAccessSnapshot + 'static> {
    pub id: String,
    pub lease: Arc<SessionResourceLease>,
    pub resources: Arc<UserSessionResources<ProjectWorkspace>>,
    pub broker: Arc<EventBroker>,
    pub templates: Arc<PromptTemplateCatalog>,
    pub questions: Arc<QuestionBroker>,
    pub asks: Arc<AgentAskBroker>,
    pub permissions: Arc<PermissionBroker<WriteTarget>>,
    pub command_permissions: Arc<PermissionBroker<CommandTarget>>,
    /// The live safety classifier toggle and decision model, shared with the
    /// slash commands through the session update path.
    pub safety: Arc<SafetyClassifierSetting>,
    /// Resolves the classifier for the live decision model; absent leaves
    /// commands ungated.
    pub command_classifier: Option<Arc<dyn CommandClassifierResolver>>,
    pub output_assessor:
        Option<Arc<dyn parrot_domain::contracts::process_output::ProcessOutputAssessorResolver>>,
    pub skills: Arc<dyn UserSkills<S>>,
    pub lifetime: Arc<Signal>,
    pub activation: Arc<StartupActivation>,
    pub task_concurrency: Arc<TaskConcurrencyBudget>,
    pub fast_mode: Arc<parrot_provider::sessions::FastMode>,
    pub provider_session_ids: Arc<super::super::provider_session_ids::FileProviderSessionIds>,
    pub standing: StandingInstruction,
    pub statistics: Arc<UserSessionStatistics>,
    /// Wall time captured when the user-session scope was created; feeds the
    /// status prompt's session-duration line. In-memory only, so a daemon
    /// restart resets the duration.
    pub started_at: SystemTime,
    pub root_identity: Arc<AgentIdentity>,
    pub modes: Arc<UserSessionModes<S>>,
    pub mcp: Arc<McpServerManager>,
    /// The session-wide output schema slot; the root agent session's blocker
    /// reads the same slot, so a post-open install reaches it.
    pub output_schema: Arc<OutputSchemaGate>,
    registry: OnceLock<Weak<AgentRegistry<S>>>,
}
impl<S: RestrictableAccessSnapshot + 'static> UserServices<S> {
    pub fn registry(&self) -> ChildResult<Arc<AgentRegistry<S>>> {
        self.registry.get().and_then(Weak::upgrade).ok_or_else(|| {
            parrot_runtime::children::ChildError::registry("the user session is shutting down")
        })
    }
    pub fn diagnostic(&self, event: &DiagnosticEvent) {
        self.lease.write_diagnostic(event);
    }
}

struct SessionChildDiagnostics {
    configured: Arc<dyn ChildDiagnostics>,
    lease: Weak<SessionResourceLease>,
}
impl ChildDiagnostics for SessionChildDiagnostics {
    fn record(&self, event: ChildDiagnostic) {
        if let Some(lease) = self.lease.upgrade() {
            let severity = if event.error_code.is_some() {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Information
            };
            let mut diagnostic = DiagnosticEvent::new("agent", event.event, severity);
            diagnostic.agent_session_id = Some(event.session_id.clone());
            diagnostic.correlation_id =
                (!event.correlation_id.is_empty()).then(|| event.correlation_id.clone());
            diagnostic.duration_milliseconds = event
                .duration_milliseconds
                .map(|duration| i64::try_from(duration).unwrap_or(i64::MAX));
            diagnostic.outcome = event.outcome.map(str::to_owned);
            diagnostic.error_code = event.error_code.map(str::to_owned);
            lease.write_diagnostic(&diagnostic);
        }
        self.configured.record(event);
    }
}

pub type WorkspaceResolver = Arc<dyn Fn(&Path) -> protocol::Result<ProjectWorkspace> + Send + Sync>;

/// Ordinary discovery for `UserSessionFactoryConfig::workspace`; candidates are not grants.
/// Discovery failures retain the protocol's invalid-workspace argument mapping.
pub fn ordinary_workspace_resolver() -> WorkspaceResolver {
    Arc::new(|directory| parrot_foundation::paths::discover_workspace(directory).map_err(invalid))
}

pub type UserSkillsFactory<S> =
    Arc<dyn Fn(&ProjectWorkspace) -> protocol::Result<Arc<dyn UserSkills<S>>> + Send + Sync>;
/// The injected adapter must append and publish the SAME permission event, in order.
/// Its durable event implementation belongs to the interaction owner, not this facade.
pub type UserPermissionFactory = Arc<
    dyn Fn(
            Arc<SessionResourceLease>,
            Arc<EventBroker>,
            bool,
        ) -> protocol::Result<Arc<PermissionBroker<WriteTarget>>>
        + Send
        + Sync,
>;

pub struct DurablePermissionEvents {
    lease: Arc<SessionResourceLease>,
    broker: Arc<EventBroker>,
}
impl parrot_runtime::interactions::PermissionEvents<WriteTarget> for DurablePermissionEvents {
    fn append<'a>(
        &'a self,
        pending: &'a parrot_runtime::interactions::PendingPermission<WriteTarget>,
    ) -> BoxFuture<'a, Result<Committed<wire::Event>, InteractionError>> {
        Box::pin(async move {
            let mut event = wire::Event::new();
            event.id = Identifier::event_id().map_err(|error| {
                InteractionError::new(
                    parrot_runtime::interactions::InteractionErrorKind::Identifier,
                    error.to_string(),
                )
            })?;
            event.agent_session_id = pending.agent_session_id.clone();
            event.set_permission_pending(map_pending_permission(pending, |target| {
                PermissionTargetDescription {
                    path: target.path.to_string_lossy().into_owned(),
                    kind: match target.kind {
                        WriteTargetKind::File => PermissionTargetDescriptionKind::File,
                        WriteTargetKind::Directory => PermissionTargetDescriptionKind::Directory,
                    },
                    scope: PermissionTargetDescriptionScope::Write,
                }
            }));
            let stored = self
                .lease
                .events
                .append(event, None)
                .await
                .map_err(|error| {
                    InteractionError::new(
                        parrot_runtime::interactions::InteractionErrorKind::Permission,
                        error.to_string(),
                    )
                })?;
            Ok(Committed::after_commit(stored.stored.event))
        })
    }
    fn publish<'a>(
        &'a self,
        event: &'a Committed<wire::Event>,
    ) -> BoxFuture<'a, Result<(), InteractionError>> {
        Box::pin(async move {
            self.broker.publish_retained(event.value());
            Ok(())
        })
    }
}

pub fn durable_permission_factory(
    timeout: Option<Duration>,
    diagnostics: Arc<dyn InteractionDiagnostics>,
) -> UserPermissionFactory {
    Arc::new(move |lease, broker, interactive| {
        PermissionBroker::new(
            interactive,
            timeout,
            diagnostics.clone(),
            Arc::new(DurablePermissionEvents { lease, broker }),
        )
        .map(Arc::new)
        .map_err(invalid)
    })
}

/// The injected adapter must append and publish the SAME command permission
/// event, in order, mirroring the write-target contract.
pub type UserCommandPermissionFactory = Arc<
    dyn Fn(
            Arc<SessionResourceLease>,
            Arc<EventBroker>,
            bool,
        ) -> protocol::Result<Arc<PermissionBroker<CommandTarget>>>
        + Send
        + Sync,
>;

pub struct DurableCommandPermissionEvents {
    lease: Arc<SessionResourceLease>,
    broker: Arc<EventBroker>,
}
impl parrot_runtime::interactions::PermissionEvents<CommandTarget>
    for DurableCommandPermissionEvents
{
    fn append<'a>(
        &'a self,
        pending: &'a parrot_runtime::interactions::PendingPermission<CommandTarget>,
    ) -> BoxFuture<'a, Result<Committed<wire::Event>, InteractionError>> {
        Box::pin(async move {
            let mut event = wire::Event::new();
            event.id = Identifier::event_id().map_err(|error| {
                InteractionError::new(
                    parrot_runtime::interactions::InteractionErrorKind::Identifier,
                    error.to_string(),
                )
            })?;
            event.agent_session_id = pending.agent_session_id.clone();
            event.set_permission_pending(map_pending_permission(pending, |target| {
                PermissionTargetDescription {
                    path: target.command.clone(),
                    kind: PermissionTargetDescriptionKind::Command,
                    scope: PermissionTargetDescriptionScope::Execute,
                }
            }));
            let stored = self
                .lease
                .events
                .append(event, None)
                .await
                .map_err(|error| {
                    InteractionError::new(
                        parrot_runtime::interactions::InteractionErrorKind::Permission,
                        error.to_string(),
                    )
                })?;
            Ok(Committed::after_commit(stored.stored.event))
        })
    }
    fn publish<'a>(
        &'a self,
        event: &'a Committed<wire::Event>,
    ) -> BoxFuture<'a, Result<(), InteractionError>> {
        Box::pin(async move {
            self.broker.publish_retained(event.value());
            Ok(())
        })
    }
}

pub fn durable_command_permission_factory(
    timeout: Option<Duration>,
    diagnostics: Arc<dyn InteractionDiagnostics>,
) -> UserCommandPermissionFactory {
    Arc::new(move |lease, broker, interactive| {
        PermissionBroker::new(
            interactive,
            timeout,
            diagnostics.clone(),
            Arc::new(DurableCommandPermissionEvents { lease, broker }),
        )
        .map(Arc::new)
        .map_err(invalid)
    })
}

pub struct UserSessionFactoryConfig<S: RestrictableAccessSnapshot + 'static> {
    pub agent_limits: parrot_foundation::config::runtime::AgentLimitsConfig,
    pub extra_concurrent_tasks: i32,
    pub fast_mode: bool,
    pub router: Arc<ModelRouter>,
    pub modes: Arc<ModeRegistry<S>>,
    pub workflows: Vec<(String, Arc<dyn ModeWorkflowFactory<S>>)>,
    pub materializer: Arc<dyn RetainedModePolicyMaterializer<S>>,
    pub source: Arc<dyn AgentFactorySource<S>>,
    pub profiles: Arc<dyn parrot_runtime::children::ProfileResolver<S>>,
    pub ids: Arc<dyn IdGenerator>,
    pub diagnostics: Arc<dyn ChildDiagnostics>,
    pub interaction_diagnostics: Arc<dyn InteractionDiagnostics>,
    pub templates: Arc<PromptTemplateCatalog>,
    pub workspace: WorkspaceResolver,
    pub launch_directory: std::path::PathBuf,
    pub skills: UserSkillsFactory<S>,
    pub permissions: UserPermissionFactory,
    pub command_permissions: UserCommandPermissionFactory,
    /// Resolves the classifier for the live decision model; absent leaves
    /// commands ungated.
    pub command_classifier: Option<Arc<dyn CommandClassifierResolver>>,
    pub output_assessor:
        Option<Arc<dyn parrot_domain::contracts::process_output::ProcessOutputAssessorResolver>>,
    /// Enabled flag and model id applied when session state has no override.
    pub safety_classifier_defaults: (bool, String),
    pub user_input_timeout: Option<Duration>,
    pub agent_ask_timeout: Duration,
    pub mcp_servers: BTreeMap<String, parrot_foundation::config::runtime::McpServerConfig>,
}

pub struct UserSessionFactory<S: RestrictableAccessSnapshot + 'static> {
    config: Arc<UserSessionFactoryConfig<S>>,
    question_clock: Arc<dyn Clock>,
    event_load_progress: Option<SessionEventLoadProgress>,
    pending: Mutex<HashMap<String, Weak<UserSessionCore<S>>>>,
}
impl<S: RestrictableAccessSnapshot + 'static> UserSessionFactory<S> {
    pub fn new(config: UserSessionFactoryConfig<S>) -> Self {
        Self::with_question_clock(config, Arc::new(parrot_foundation::clock::SystemClock))
    }

    /// Uses the supplied clock for real session-owned question deadlines and pending projections.
    pub fn with_question_clock(config: UserSessionFactoryConfig<S>, clock: Arc<dyn Clock>) -> Self {
        Self {
            config: Arc::new(config),
            question_clock: clock,
            event_load_progress: None,
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_event_load_progress(mut self, progress: Option<SessionEventLoadProgress>) -> Self {
        self.event_load_progress = progress;
        self
    }
}

struct Histories<S: RestrictableAccessSnapshot + 'static> {
    services: Arc<UserServices<S>>,
    repository: ConversationRepository,
}
impl<S: RestrictableAccessSnapshot + 'static> Histories<S> {
    fn lineage(&self) -> ChildResult<AgentDirectoryLineage> {
        let records = self
            .services
            .lease
            .metadata()
            .read_agent_lineage()
            .map_err(|error| child(error.to_string()))?;
        Ok(AgentDirectoryLineage::resolve(&records))
    }

    async fn refresh_all(&self) -> ChildResult<()> {
        let lineage = self.lineage()?;
        for directory in lineage.directories() {
            let path: Vec<_> = directory.name_path.iter().map(String::as_str).collect();
            let scratch = self
                .services
                .resources
                .agent_scratch(&path)
                .map_err(child_io)?;
            let file = AgentHistoryFile::new(
                self.services.lease.selected_root().clone(),
                scratch.history_path(),
                directory.session_ids.clone(),
            )
            .map_err(|error| child(error.to_string()))?;
            file.refresh(&self.repository, directory.session_ids.last().unwrap())
                .await
                .map_err(|error| child(error.to_string()))?;
        }
        for agent in self
            .repository
            .agent_history_session_ids()
            .await
            .map_err(|error| child(error.to_string()))?
        {
            if !lineage.contains(&agent) {
                let mut diagnostic = DiagnosticEvent::new(
                    "session",
                    "agent_history_unresolved",
                    DiagnosticSeverity::Warning,
                );
                diagnostic.agent_session_id = Some(agent);
                self.services.diagnostic(&diagnostic);
            }
        }
        Ok(())
    }
}
impl<S: RestrictableAccessSnapshot + 'static> HistoryPreparer for Histories<S> {
    fn prepare<'a>(
        &'a self,
        identity: &'a AgentIdentity,
    ) -> BoxFuture<'a, ChildResult<AgentHistoryView>> {
        Box::pin(async move {
            self.services
                .lease
                .metadata()
                .remember_agent(AgentLineageRecord::new(
                    &identity.session.session_id,
                    &identity.session.parent_session_id,
                    &identity.session.name,
                ))
                .map_err(|error| child(error.to_string()))?;
            let path: Vec<_> = identity.name_path.iter().map(String::as_str).collect();
            let scratch = self
                .services
                .resources
                .agent_scratch(&path)
                .map_err(child_io)?;
            let lineage = self.lineage()?;
            let occupants = lineage.occupants_of(&identity.name_path, &identity.session.session_id);
            let file = AgentHistoryFile::new(
                self.services.lease.selected_root().clone(),
                scratch.history_path(),
                occupants,
            )
            .map_err(|error| child(error.to_string()))?;
            self.repository
                .bind_agent_history(identity.session.session_id.clone(), Arc::new(file))
                .map_err(Into::into)
        })
    }
}

struct Main<S: RestrictableAccessSnapshot + 'static> {
    model: ResolvedModelSelection,
    mode: SessionMode<S>,
    scope: Arc<Scope<S>>,
    session: Arc<RuntimeSession<S>>,
}
type MutationJoin = Arc<AsyncMutex<Option<tokio::task::JoinHandle<()>>>>;
#[derive(Default)]
struct MutationState {
    closing: bool,
    failure: Option<RpcError>,
    tasks: Vec<MutationJoin>,
}
struct OwnedMutations {
    state: Mutex<MutationState>,
    runtime: tokio::runtime::Handle,
}
impl OwnedMutations {
    fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            state: Mutex::new(MutationState::default()),
            runtime,
        }
    }
    fn spawn<F>(&self, work: impl FnOnce() -> F + Send + 'static) -> protocol::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut state = self.state.lock().expect("user mutations poisoned");
        if state.closing {
            return Err(RpcError::new(
                RpcCode::Unavailable,
                "the user session is shutting down",
            ));
        }
        state.tasks.push(Arc::new(AsyncMutex::new(Some(
            self.runtime.spawn(async move { work().await }),
        ))));
        Ok(())
    }
    fn observe<T, F>(
        &self,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> BoxFuture<'static, protocol::Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        let (send, receive) = oneshot::channel();
        let admitted = self.spawn(move || async move {
            let result = work().await;
            let _ = send.send(result);
        });
        Box::pin(async move {
            admitted?;
            receive.await.map_err(internal)
        })
    }
    fn synchronous<T>(
        &self,
        operation: impl FnOnce() -> protocol::Result<T>,
    ) -> protocol::Result<T> {
        let state = self.state.lock().expect("user mutations poisoned");
        if state.closing {
            return Err(RpcError::new(
                RpcCode::Unavailable,
                "the user session is shutting down",
            ));
        }
        operation()
    }
    fn stop(&self) {
        self.state.lock().expect("user mutations poisoned").closing = true;
    }
    fn is_stopping(&self) -> bool {
        self.state.lock().expect("user mutations poisoned").closing
    }
    async fn join(&self) -> protocol::Result<()> {
        let tasks = self
            .state
            .lock()
            .expect("user mutations poisoned")
            .tasks
            .clone();
        for task in tasks {
            let mut slot = task.lock().await;
            if let Some(task) = slot.as_mut()
                && let Err(error) = task.await
            {
                self.state
                    .lock()
                    .expect("user mutations poisoned")
                    .failure
                    .get_or_insert_with(|| internal(error));
            }
            *slot = None;
        }
        self.state
            .lock()
            .expect("user mutations poisoned")
            .failure
            .clone()
            .map_or(Ok(()), Err)
    }
}
struct ObservationCancellation {
    observer: Arc<Signal>,
    lifetime: Arc<Signal>,
}
impl Cancellation for ObservationCancellation {
    fn is_cancelled(&self) -> bool {
        self.observer.is_cancelled() || self.lifetime.is_cancelled()
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            tokio::select! { _ = self.observer.cancelled() => {}, _ = self.lifetime.cancelled() => {} }
        })
    }
}

/// A queued prompt in flight; its run publishes the main agent's ModeTurnCompleted.
struct QueuedPrompt(Arc<AtomicUsize>);
impl QueuedPrompt {
    fn hold(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count.clone())
    }
}
impl Drop for QueuedPrompt {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct UserSessionCore<S: RestrictableAccessSnapshot + 'static> {
    pub services: Arc<UserServices<S>>,
    pub registry: Arc<AgentRegistry<S>>,
    modes: Arc<UserSessionModes<S>>,
    materializer: Arc<dyn RetainedModePolicyMaterializer<S>>,
    main: Mutex<Main<S>>,
    update_gate: AsyncMutex<()>,
    mutations: OwnedMutations,
    queued_prompts: Arc<AtomicUsize>,
    close: AsyncMutex<Option<protocol::Result<()>>>,
}

impl<S: RestrictableAccessSnapshot + 'static> UserSessionCore<S> {
    async fn create(
        config: Arc<UserSessionFactoryConfig<S>>,
        question_clock: Arc<dyn Clock>,
        event_load_progress: Option<SessionEventLoadProgress>,
        lease: Arc<SessionResourceLease>,
        initialization: SessionInitialization,
        settled_on_error: &mut bool,
    ) -> protocol::Result<Arc<Self>> {
        let workspace = (config.workspace)(&config.launch_directory)?;
        let resources = Arc::new(
            UserSessionResources::new(
                lease.selected_root().clone(),
                initialization.id.clone(),
                workspace,
            )
            .map_err(internal)?,
        );
        let state = lease.metadata().read_session_state().map_err(internal)?;
        let repository =
            ConversationRepository::new(lease.events.clone(), lease.metadata().clone())
                .map_err(internal)?
                .with_image_store(lease.images.store().clone())
                .map_err(internal)?;
        let identity = AgentIdentity::root(
            state.root_agent_session_id,
            state.root_agent_name,
            config.templates.clone(),
        );
        let modes = Arc::new(
            UserSessionModes::new(config.modes.clone(), config.workflows.clone())
                .map_err(invalid)?,
        );
        let names: Vec<_> = identity.name_path.iter().map(String::as_str).collect();
        modes.attach(resources.agent_scratch(&names).map_err(internal)?);
        let mode = modes.resolve(&state.mode.mode).map_err(invalid)?;
        let model = config
            .router
            .resolve(&initialization.model.selector)
            .map_err(invalid)?;
        let broker = Arc::new(EventBroker::new());
        let lifetime = Arc::new(Signal::new());
        let questions = Arc::new(
            QuestionBroker::with_clock(
                config.user_input_timeout,
                question_clock.clone(),
                config.interaction_diagnostics.clone(),
            )
            .map_err(invalid)?,
        );
        std::fs::create_dir_all(resources.scratch_directory()).map_err(internal)?;
        let progress = event_load_progress.map(|observe| {
            let id = initialization.id.value().to_owned();
            Arc::new(move |count| observe(&id, count)) as parrot_storage::events::EventLoadProgress
        });
        let statistics = lease
            .events
            .restore_runtime_statistics(identity.session.session_id.clone(), progress)
            .await
            .map_err(internal)?;
        let states = Arc::new(AgentStateFiles::new(lease.selected_root().clone()));
        let root_state = states
            .open(&identity.name_path, &identity.session.session_id)
            .await
            .map_err(internal)?;
        let saved_root = root_state.load().await.map_err(internal)?;
        if initialization.resumed && saved_root.is_none() {
            return Err(internal("root agent state is missing"));
        }
        if saved_root.as_ref().is_some_and(|saved| {
            saved.descriptor.name != identity.session.name
                || saved.descriptor.parent_session_id.is_some()
                || !saved.descriptor.local_scope.is_empty()
                || saved.descriptor.completion_delivery
                    != parrot_domain::values::agent_state::CompletionDeliverySnapshot::Automatic
        }) {
            return Err(internal(
                "root snapshot has an invalid scope or completion delivery",
            ));
        }
        *settled_on_error = false;
        let permissions = (config.permissions)(
            lease.clone(),
            broker.clone(),
            initialization.interactive_permissions,
        )?;
        let command_permissions = (config.command_permissions)(
            lease.clone(),
            broker.clone(),
            initialization.interactive_permissions,
        )?;
        let mcp = McpServerManager::connect(&config.mcp_servers).await;
        for (name, _) in mcp.failures() {
            lease.write_diagnostic(&DiagnosticEvent {
                error_code: Some(name.clone()),
                ..DiagnosticEvent::new("mcp", "server_connect_failed", DiagnosticSeverity::Warning)
            });
        }
        let provider_session_ids = Arc::new(
            super::super::provider_session_ids::FileProviderSessionIds::open(
                resources.root().join("provider_sessions.json"),
                {
                    let lease = lease.clone();
                    Arc::new(move |failure: &str| {
                        lease.write_diagnostic(&DiagnosticEvent {
                            error_code: Some(failure.to_owned()),
                            ..DiagnosticEvent::new(
                                "provider_session",
                                "id_store_write_failed",
                                DiagnosticSeverity::Warning,
                            )
                        })
                    })
                },
            ),
        );
        let services = Arc::new(UserServices {
            id: initialization.id.value().into(),
            lease: lease.clone(),
            resources: resources.clone(),
            broker,
            templates: config.templates.clone(),
            questions,
            asks: Arc::new(AgentAskBroker::new(
                config.agent_ask_timeout,
                question_clock.clone(),
            )),
            permissions,
            command_permissions,
            command_classifier: config.command_classifier.clone(),
            output_assessor: config.output_assessor.clone(),
            skills: (config.skills)(resources.workspace())?,
            lifetime: lifetime.clone(),
            activation: Arc::new(StartupActivation::new()),
            task_concurrency: TaskConcurrencyBudget::new(
                usize::try_from(
                    initialization
                        .extra_concurrent_tasks
                        .unwrap_or(config.extra_concurrent_tasks),
                )
                .map_err(invalid)?,
            ),
            fast_mode: Arc::new(parrot_provider::sessions::FastMode::new(
                initialization.fast_mode.unwrap_or(config.fast_mode),
            )),
            safety: Arc::new(SafetyClassifierSetting::new(
                initialization
                    .safety_classifier_enabled
                    .unwrap_or(config.safety_classifier_defaults.0),
                initialization
                    .decision_model
                    .clone()
                    .unwrap_or_else(|| config.safety_classifier_defaults.1.clone()),
            )),
            provider_session_ids,
            standing: StandingInstruction::new(config.templates.clone()),
            statistics,
            started_at: question_clock.utc_now(),
            root_identity: identity.clone(),
            modes: modes.clone(),
            mcp,
            output_schema: Arc::new(OutputSchemaGate::default()),
            registry: OnceLock::new(),
        });
        let mut cleanup_registry = None;
        let mut cleanup_scope = None;
        let mut cleanup_core = None;
        let mut migration_blocked = false;
        let initialized = async {
            let source = config.source.create(services.clone())?;
            let histories = Arc::new(Histories {
                services: services.clone(),
                repository: repository.clone(),
            });
            let bind = source.bind.clone();
            let registry = AgentRegistry::new(RegistryConfig {
                agent_limits: config.agent_limits,
                profiles: config.profiles.clone(),
                factory: source.factory.clone(),
                histories: histories.clone(),
                states,
                router: config.router.clone(),
                ids: config.ids.clone(),
                diagnostics: Arc::new(SessionChildDiagnostics {
                    configured: config.diagnostics.clone(),
                    lease: Arc::downgrade(&lease),
                }),
                retained: RetainedAgentBudget::new(1024),
                lifetime: lifetime.clone(),
                validate_child: bind.clone(),
            });
            cleanup_registry = Some(registry.clone());
            services
                .registry
                .set(Arc::downgrade(&registry))
                .map_err(|_| internal("user registry already bound"))?;
            histories.refresh_all().await.map_err(internal)?;
            let history = histories.prepare(&identity).await.map_err(internal)?;
            history.refresh().await.map_err(internal)?;
            let selection = modes
                .capture_turn_selection(
                    mode.profile().id(),
                    model.clone(),
                    config.materializer.as_ref(),
                )
                .map_err(invalid)?;
            let agent_state = if initialization.resumed {
                root_state
            } else {
                registry
                    .prepare_state(&identity, &selection, "", CompletionDelivery::Automatic)
                    .await
                    .map_err(internal)?
            };
            let cell = Arc::new(SelectionCell::new(selection, PolicyLineage::root()));
            let parent = parrot_runtime::children::ParentScope::<S>::completion(
                identity.clone(),
                None,
                CompletionDelivery::Automatic,
                config.ids.clone(),
            );
            let parts = source
                .factory
                .create(PreparedScope {
                    agent_state,
                    identity: identity.clone(),
                    history: history.clone(),
                    selection: cell.clone(),
                    lineage: PolicyLineage::root(),
                    parent_completion: parent,
                    lifetime: lifetime.clone(),
                })
                .await
                .map_err(internal)?;
            let scope = Scope::create(ScopeConfig {
                authority: registry.clone(),
                identity,
                history,
                selection: cell,
                parent: None,
                delivery: CompletionDelivery::Automatic,
                retention: None,
                parts,
            })
            .join()
            .await
            .map_err(internal)?;
            cleanup_scope = Some(scope.clone());
            bind(&scope)
                .and_then(|()| registry.register_root(scope.clone()))
                .map_err(internal)?;
            scope
                .spawner()
                .restore_children()
                .map_err(internal)?
                .join()
                .await
                .map_err(internal)?;
            let session = scope.get_service::<RuntimeSession<S>>().map_err(internal)?;
            let core = Arc::new(Self {
                services: services.clone(),
                registry,
                modes,
                materializer: config.materializer.clone(),
                main: Mutex::new(Main {
                    model,
                    mode,
                    scope,
                    session: session.clone(),
                }),
                update_gate: AsyncMutex::new(()),
                mutations: OwnedMutations::new(services.lease.runtime_handle()),
                queued_prompts: Arc::new(AtomicUsize::new(0)),
                close: AsyncMutex::new(None),
            });
            cleanup_core = Some(core.clone());
            let events = services.broker.subscribe();
            let drain_state = session.watch_drain_state();
            let weak = Arc::downgrade(&core);
            core.mutations
                .spawn(move || Self::complete_unowned_turns(weak, events, drain_state))?;
            core.activate_recovery(&mut migration_blocked).await?;
            Ok(core)
        }
        .await;
        if initialized.is_err() {
            let mut joined = true;
            if let Some(core) = &cleanup_core {
                core.mutations.stop();
            }
            if let Some(registry) = &cleanup_registry {
                let cleanup = if migration_blocked {
                    close_blocked_recovery(registry).await
                } else {
                    suspend_registry(registry).await
                };
                joined &= cleanup.is_ok();
            }
            if let Some(scope) = &cleanup_scope
                && !cleanup_registry
                    .as_ref()
                    .is_some_and(|registry| registry.contains(scope))
            {
                joined &= suspend_scopes(vec![scope.clone()]).await.is_ok();
            }
            lifetime.cancel();
            services.questions.close();
            services.asks.close();
            services.permissions.close().await;
            services.mcp.close().await;
            if let Some(registry) = cleanup_registry {
                joined &= registry.shutdown().join().await.is_ok();
            }
            if let Some(scope) = cleanup_scope {
                joined &= scope.close().join().await.is_ok();
            }
            if let Some(core) = cleanup_core {
                joined &= core.mutations.join().await.is_ok();
            }
            services.broker.complete();
            *settled_on_error = (*settled_on_error || migration_blocked) && joined;
        }
        initialized
    }
    async fn activate_recovery(
        self: &Arc<Self>,
        migration_blocked: &mut bool,
    ) -> protocol::Result<()> {
        let scopes = self.registry.snapshot_scopes();
        let schedulers = scopes
            .iter()
            .map(|scope| {
                scope
                    .get_service::<RuntimeTaskScheduler<S>>()
                    .map_err(internal)
            })
            .collect::<protocol::Result<Vec<_>>>()?;
        for scheduler in &schedulers {
            scheduler.resolve_workers().await.map_err(internal)?;
        }
        let migration_exclusions = self
            .migrate_legacy_tasks(&scopes, &schedulers, migration_blocked)
            .await?;
        for scheduler in &schedulers {
            scheduler.prepare_recovery().await.map_err(internal)?;
        }
        for scheduler in &schedulers {
            scheduler.finalize_preparing().await.map_err(internal)?;
        }
        let mut claimed = migration_exclusions.clone();
        for scheduler in &schedulers {
            claimed.extend(scheduler.claimed_worker_ids().await);
        }
        let mut reserved = HashSet::new();
        self.reserve_recovery(&scopes, &claimed, &mut reserved)
            .await?;
        for scheduler in &schedulers {
            scheduler
                .activate_executions()
                .join()
                .await
                .map_err(internal)?;
        }
        claimed = migration_exclusions;
        for scheduler in &schedulers {
            claimed.extend(scheduler.claimed_worker_ids().await);
        }
        self.reserve_recovery(&scopes, &claimed, &mut reserved)
            .await?;
        for scope in &scopes {
            let id = &scope.identity().session.session_id;
            if claimed.contains(id) || reserved.contains(id) {
                continue;
            }
            let session = scope.get_service::<RuntimeSession<S>>().map_err(internal)?;
            if session.has_recovery_work().await.map_err(internal)? {
                session.recover();
            }
        }
        for scheduler in &schedulers {
            scheduler
                .activate_notifications()
                .join()
                .await
                .map_err(internal)?;
        }
        Ok(())
    }
    async fn migrate_legacy_tasks(
        &self,
        scopes: &[Arc<Scope<S>>],
        schedulers: &[Arc<RuntimeTaskScheduler<S>>],
        migration_blocked: &mut bool,
    ) -> protocol::Result<HashSet<String>> {
        let indices = scopes
            .iter()
            .enumerate()
            .map(|(index, scope)| (scope.identity().session.session_id.clone(), index))
            .collect::<HashMap<_, _>>();
        let mut migrations = Vec::with_capacity(scopes.len());
        let mut owned = HashMap::<String, Vec<String>>::new();
        let mut obsolete = HashSet::new();
        for (scope, scheduler) in scopes.iter().zip(schedulers) {
            let migration = scheduler.capture_migration().await;
            if migration != TaskGraphMigrationSnapshot::Current {
                let workers = scheduler.capture_owned_workers().await.map_err(internal)?;
                obsolete.extend(workers.iter().cloned());
                owned.insert(scope.identity().session.session_id.clone(), workers);
            }
            if let TaskGraphMigrationSnapshot::Retiring {
                disposition,
                excluded_session_ids,
            } = &migration
            {
                obsolete.extend(excluded_session_ids.iter().cloned());
                if *disposition == TaskMigrationDisposition::CancelObsolete {
                    obsolete.insert(scope.identity().session.session_id.clone());
                }
            }
            migrations.push(migration);
        }
        let mut frontier = obsolete.iter().cloned().collect::<Vec<_>>();
        while let Some(id) = frontier.pop() {
            let index = *indices
                .get(&id)
                .ok_or_else(|| internal("legacy migration worker is not retained"))?;
            let workers = match owned.get(&id) {
                Some(workers) => workers.clone(),
                None => {
                    let workers = schedulers[index]
                        .capture_owned_workers()
                        .await
                        .map_err(internal)?;
                    owned.insert(id, workers.clone());
                    workers
                }
            };
            for worker in workers {
                if obsolete.insert(worker.clone()) {
                    frontier.push(worker);
                }
            }
        }
        let mut known_inputs = HashMap::<String, HashSet<String>>::new();
        for scheduler in schedulers {
            for (session_id, message_id) in scheduler.capture_migration_notices().await {
                known_inputs
                    .entry(session_id)
                    .or_default()
                    .insert(message_id);
            }
        }
        for id in &obsolete {
            let scope = &scopes[indices[id]];
            let saved = scope
                .agent_state()
                .load()
                .await
                .map_err(internal)?
                .ok_or_else(|| internal("legacy worker state is missing"))?;
            if let Some(execution) = saved.execution {
                known_inputs
                    .entry(id.clone())
                    .or_default()
                    .insert(execution.initial_message_id);
                known_inputs
                    .entry(scope.identity().session.parent_session_id.clone())
                    .or_default()
                    .insert(format!("{}.parent", execution.execution_id));
            }
        }
        for id in &obsolete {
            if let Some(message_id) = schedulers[indices[id]]
                .find_ambiguous_migration_input(known_inputs.entry(id.clone()).or_default())
                .await
                .map_err(internal)?
            {
                *migration_blocked = true;
                return Err(RpcError::new(
                    RpcCode::FailedPrecondition,
                    format!(
                        "legacy task migration blocked for /{}: pending input {message_id} has no provable task ownership; resolve the pending input before reopening",
                        scopes[indices[id]].identity().name_path.join("/")
                    ),
                ));
            }
        }
        let root = self.main.lock().expect("user main poisoned").scope.clone();
        self.registry
            .prepare_state(
                root.identity(),
                &root.selection().current().map_err(internal)?,
                "",
                CompletionDelivery::Automatic,
            )
            .await
            .map_err(internal)?;
        let mut retiring = Vec::new();
        let mut exclusions = HashSet::new();
        for (index, scope) in scopes.iter().enumerate() {
            let id = &scope.identity().session.session_id;
            if migrations[index] == TaskGraphMigrationSnapshot::Current && !obsolete.contains(id) {
                continue;
            }
            let disposition = if obsolete.contains(id) {
                TaskMigrationDisposition::CancelObsolete
            } else {
                TaskMigrationDisposition::Reassign
            };
            let mut excluded = owned.get(id).cloned().unwrap_or_default();
            if disposition == TaskMigrationDisposition::CancelObsolete {
                excluded.push(id.clone());
            }
            if let TaskGraphMigrationSnapshot::Retiring {
                excluded_session_ids,
                ..
            } = &migrations[index]
            {
                excluded.extend(excluded_session_ids.iter().cloned());
            }
            exclusions.extend(excluded.iter().cloned());
            schedulers[index]
                .prepare_migration(disposition, excluded)
                .await
                .map_err(internal)?;
            retiring.push(index);
        }
        retiring.sort_by_key(|index| std::cmp::Reverse(scopes[*index].identity().session.depth));
        for index in retiring {
            schedulers[index].retire_legacy().await.map_err(internal)?;
        }
        Ok(exclusions)
    }
    async fn reserve_recovery(
        self: &Arc<Self>,
        scopes: &[Arc<Scope<S>>],
        claimed: &HashSet<String>,
        reserved: &mut HashSet<String>,
    ) -> protocol::Result<()> {
        for scope in scopes {
            let id = &scope.identity().session.session_id;
            if claimed.contains(id) || reserved.contains(id) {
                continue;
            }
            let checkpoint = scope
                .agent_state()
                .load()
                .await
                .map_err(internal)?
                .ok_or_else(|| internal("agent restoration snapshot is missing"))?
                .execution;
            let Some(checkpoint) = checkpoint else {
                continue;
            };
            let session = scope.get_service::<RuntimeSession<S>>().map_err(internal)?;
            let handles = session.recover_owned_reserved().map_err(internal)?;
            handles.reservation.join().await.map_err(internal)?;
            if checkpoint.terminal.is_some() {
                handles.execution.join().await.map_err(internal)?;
            } else {
                reserved.insert(id.clone());
                let weak = Arc::downgrade(self);
                self.mutations.spawn(move || async move {
                    let recovered = handles.execution.join().await;
                    let Some(core) = weak.upgrade() else { return };
                    if core.mutations.is_stopping() {
                        return;
                    }
                    let outcome = async {
                        recovered.map_err(internal)?;
                        if session.has_recovery_work().await.map_err(internal)? {
                            session.recover();
                        }
                        Ok::<_, RpcError>(())
                    }
                    .await;
                    if outcome.is_err() && !core.mutations.is_stopping() {
                        core.diagnostic_failure("execution_recovery_failed");
                    }
                })?;
                continue;
            }
            // The public result is retained, but any newer pending input needs a raw wake.
            if session.has_recovery_work().await.map_err(internal)? {
                session.recover();
            }
            reserved.insert(id.clone());
        }
        Ok(())
    }
    fn owned_mutation<T, F>(
        self: &Arc<Self>,
        operation: impl FnOnce(Arc<Self>) -> F + Send + 'static,
    ) -> BoxFuture<'static, protocol::Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = protocol::Result<T>> + Send + 'static,
    {
        let core = self.clone();
        let observer = self.mutations.observe(move || operation(core));
        Box::pin(async move { observer.await? })
    }
    fn observe_operation<'a, T, F>(
        self: &'a Arc<Self>,
        cancellation: &'a dyn Cancellation,
        operation: impl FnOnce(Arc<Self>, Arc<dyn Cancellation>) -> F + Send + 'static,
    ) -> BoxFuture<'a, protocol::Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = protocol::Result<T>> + Send + 'static,
    {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(RpcError::cancelled());
            }
            let signal = Arc::new(Signal::new());
            let linked: Arc<dyn Cancellation> = Arc::new(ObservationCancellation {
                observer: signal.clone(),
                lifetime: self.services.lifetime.clone(),
            });
            let _guard = CallerSignal(signal);
            let observer = self.owned_mutation(move |core| operation(core, linked));
            tokio::select! { biased; result = observer => result, _ = cancellation.cancelled() => Err(RpcError::cancelled()) }
        })
    }
    fn selected(
        &self,
    ) -> (
        ResolvedModelSelection,
        String,
        Arc<RuntimeSession<S>>,
        Arc<Scope<S>>,
    ) {
        let main = self.main.lock().expect("user main poisoned");
        (
            main.model.clone(),
            main.mode.profile().id().into(),
            main.session.clone(),
            main.scope.clone(),
        )
    }
    fn snapshot(&self) -> wire::UserSession {
        let (model, mode, _, _) = self.selected();
        wire::UserSession {
            id: self.services.id.clone(),
            model: model.requested_selector.value.clone(),
            mode,
            extra_concurrent_tasks: i32::try_from(self.services.task_concurrency.get_limit())
                .expect("the session task limit fits in i32"),
            fast_mode: self.services.fast_mode.is_enabled(),
            safety_classifier_enabled: self.services.safety.is_enabled(),
            decision_model: self.services.safety.model(),
            working_directory: self
                .services
                .resources
                .workspace()
                .launch_directory()
                .to_string_lossy()
                .into_owned(),
            ..wire::UserSession::new()
        }
    }
    fn publish_metadata(&self, model: &ResolvedModelSelection) -> protocol::Result<()> {
        self.services
            .lease
            .metadata()
            .update_model_selection(&SessionModelSelection {
                provider_id: model.canonical_model.provider.id().into(),
                canonical_model: model.canonical_model.selector(),
                selector: model.requested_selector.value.clone(),
            })
            .map_err(internal)
    }
    async fn update(
        &self,
        model: Option<ResolvedModelSelection>,
        mode: Option<String>,
        extra_concurrent_tasks: Option<i32>,
        fast_mode: Option<bool>,
        safety_classifier_enabled: Option<bool>,
        decision_model: Option<String>,
    ) -> protocol::Result<()> {
        let _gate = self.update_gate.lock().await;
        if let Some(enabled) = fast_mode {
            self.services
                .lease
                .metadata()
                .update_fast_mode(enabled)
                .map_err(internal)?;
            self.services.fast_mode.set_enabled(enabled);
        }
        if safety_classifier_enabled.is_some() || decision_model.is_some() {
            let enabled =
                safety_classifier_enabled.unwrap_or_else(|| self.services.safety.is_enabled());
            let model = decision_model
                .clone()
                .unwrap_or_else(|| self.services.safety.model());
            self.services
                .lease
                .metadata()
                .update_safety_classifier(enabled, &model)
                .map_err(internal)?;
            self.services.safety.set_enabled(enabled);
            if let Some(model) = decision_model {
                self.services.safety.set_model(model);
            }
        }
        if let Some(limit) = extra_concurrent_tasks {
            let capacity = usize::try_from(limit).map_err(invalid)?;
            self.services
                .lease
                .metadata()
                .update_task_limit(limit)
                .map_err(internal)?;
            self.services.task_concurrency.set_limit(capacity);
        }
        if model.is_none() && mode.is_none() {
            return Ok(());
        }
        let (previous, previous_mode, session, _) = self.selected();
        let next_mode = self
            .modes
            .resolve(mode.as_deref().unwrap_or(&previous_mode))
            .map_err(invalid)?;
        let mut selected = self
            .modes
            .capture_turn_selection(
                next_mode.profile().id(),
                model.clone().unwrap_or(previous),
                self.materializer.as_ref(),
            )
            .map_err(invalid)?;
        if previous_mode != next_mode.profile().id() {
            self.services
                .lease
                .metadata()
                .update_mode(next_mode.profile().id())
                .await
                .map_err(internal)?;
        }
        {
            let mut main = self.main.lock().expect("user main poisoned");
            // A model-only preset can commit while the durable mode write awaits.
            // Only an explicitly supplied model replaces that newer choice.
            selected.model = model.unwrap_or_else(|| main.model.clone());
            session
                .backend()
                .update_selection(selected.clone())
                .map_err(internal)?;
            main.model = selected.model;
            main.mode = next_mode;
            self.publish_metadata(&main.model)?;
        }
        let scope = self.main.lock().expect("user main poisoned").scope.clone();
        let selected = scope.selection().current().map_err(internal)?;
        let mut snapshot = scope
            .agent_state()
            .load()
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("root agent state is missing"))?;
        snapshot.descriptor.selection = parrot_domain::values::agent_state::SelectionSnapshot {
            profile_id: selected.profile.id,
            model_selector: selected.model.requested_selector.value,
        };
        scope
            .agent_state()
            .update(
                parrot_domain::values::agent_state::AgentStateUpdate::Descriptor(
                    snapshot.descriptor,
                ),
            )
            .await
            .map_err(internal)?;
        Ok(())
    }
    fn update_model(&self, model: ResolvedModelSelection) -> protocol::Result<()> {
        {
            let mut main = self.main.lock().expect("user main poisoned");
            let selection = self
                .modes
                .capture_turn_selection(
                    main.mode.profile().id(),
                    model.clone(),
                    self.materializer.as_ref(),
                )
                .map_err(internal)?;
            main.session
                .backend()
                .update_selection(selection)
                .map_err(internal)?;
            main.model = model;
            self.publish_metadata(&main.model)
        }
    }
    async fn publish(&self, mut event: wire::Event) -> protocol::Result<()> {
        if event.id.is_empty() {
            event.id = Identifier::event_id().map_err(internal)?;
        }
        let committed = self
            .services
            .lease
            .events
            .append(event, None)
            .await
            .map_err(internal)?;
        self.services
            .broker
            .publish_retained(&committed.stored.event);
        Ok(())
    }
    async fn close_core(&self) -> protocol::Result<()> {
        let mut closed = self.close.lock().await;
        if let Some(result) = closed.as_ref() {
            return result.clone();
        }
        self.mutations.stop();
        let mut failure = suspend_registry(&self.registry).await.err();
        self.services.lifetime.cancel();
        self.services.questions.close();
        self.services.asks.close();
        self.services.permissions.close().await;
        self.services.mcp.close().await;
        let shutdown = self.registry.shutdown();
        if let Err(error) = shutdown.join().await {
            failure.get_or_insert_with(|| internal(error));
        }
        if let Err(error) = self.mutations.join().await {
            failure.get_or_insert(error);
        }
        self.services.broker.complete();
        if failure.is_none() {
            self.services.diagnostic(&DiagnosticEvent::new(
                "session",
                "producers_stopped",
                DiagnosticSeverity::Information,
            ));
            self.services.lease.confirm_producers_settled();
        }
        let result = failure.map_or(Ok(()), Err);
        *closed = Some(result.clone());
        result
    }
}

async fn close_blocked_recovery<S: RestrictableAccessSnapshot + 'static>(
    registry: &Arc<AgentRegistry<S>>,
) -> protocol::Result<()> {
    registry
        .freeze_admissions()
        .join()
        .await
        .map_err(internal)?;
    let scopes = registry.snapshot_scopes();
    let schedulers = scopes
        .iter()
        .map(|scope| {
            scope
                .get_service::<RuntimeTaskScheduler<S>>()
                .map_err(internal)
        })
        .collect::<protocol::Result<Vec<_>>>()?;
    let freezes = schedulers
        .iter()
        .map(|scheduler| scheduler.freeze_for_suspension())
        .collect::<Vec<_>>();
    let mut failure = None;
    for freeze in freezes {
        if let Err(error) = freeze.join().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    for scope in scopes {
        let session = scope.get_service::<RuntimeSession<S>>().map_err(internal)?;
        if let Err(error) = session.close_unactivated().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    let suspensions = schedulers
        .iter()
        .map(|scheduler| scheduler.suspend())
        .collect::<Vec<_>>();
    for suspension in suspensions {
        if let Err(error) = suspension.join().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    failure.map_or(Ok(()), Err)
}

async fn suspend_registry<S: RestrictableAccessSnapshot + 'static>(
    registry: &Arc<AgentRegistry<S>>,
) -> protocol::Result<()> {
    let freeze = registry.freeze_admissions().join().await.map_err(internal);
    let suspended = suspend_scopes(registry.snapshot_scopes()).await;
    freeze.and(suspended)
}

async fn suspend_scopes<S: RestrictableAccessSnapshot + 'static>(
    scopes: Vec<Arc<Scope<S>>>,
) -> protocol::Result<()> {
    let mut failure = None;
    let mut schedulers = Vec::new();
    let mut sessions = Vec::new();
    for scope in scopes {
        match scope.get_service::<RuntimeTaskScheduler<S>>() {
            Ok(scheduler) => schedulers.push(scheduler),
            Err(error) => {
                failure.get_or_insert_with(|| internal(error));
            }
        }
        match scope.get_service::<RuntimeSession<S>>() {
            Ok(session) => sessions.push(session),
            Err(error) => {
                failure.get_or_insert_with(|| internal(error));
            }
        }
    }
    let freezes = schedulers
        .iter()
        .map(|scheduler| scheduler.freeze_for_suspension())
        .collect::<Vec<_>>();
    for freeze in freezes {
        if let Err(error) = freeze.join().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    for session in &sessions {
        session.suspend_handle();
    }
    let suspensions = schedulers
        .iter()
        .map(|scheduler| scheduler.suspend())
        .collect::<Vec<_>>();
    for session in sessions {
        if let Err(error) = session.suspend().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    for suspension in suspensions {
        if let Err(error) = suspension.join().await {
            failure.get_or_insert_with(|| internal(error));
        }
    }
    failure.map_or(Ok(()), Err)
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(RpcCode::Internal, error.to_string())
}
fn invalid(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(RpcCode::InvalidArgument, error.to_string())
}
fn status_error(
    error: OperationError<parrot_runtime::active_work::status::StatusError>,
) -> RpcError {
    match error {
        OperationError::Cancelled => RpcError::cancelled(),
        OperationError::Failed(error) => internal(error),
    }
}
fn interaction_stopped(error: RpcError) -> InteractionError {
    InteractionError::new(
        parrot_runtime::interactions::InteractionErrorKind::Disposed,
        error.to_string(),
    )
}
fn child(message: impl Into<String>) -> parrot_runtime::children::ChildError {
    parrot_runtime::children::ChildError::registry(message)
}
fn child_io(error: std::io::Error) -> parrot_runtime::children::ChildError {
    child(error.to_string())
}

impl<S: RestrictableAccessSnapshot + 'static> UserSessionCore<S> {
    async fn send(
        self: &Arc<Self>,
        mut parts: Vec<ConversationPart>,
        mut message_id: String,
        delivery: wire::Delivery,
        caller: Arc<dyn Cancellation>,
    ) -> protocol::Result<Admission> {
        let (session, mode, selection) = {
            let main = self.main.lock().expect("user main poisoned");
            (
                main.session.clone(),
                main.mode.clone(),
                main.scope.selection().capture().map_err(internal)?,
            )
        };
        mode.prepare().map_err(invalid)?;
        if matches!(
            delivery,
            wire::Delivery::DELIVERY_STEER | wire::Delivery::DELIVERY_STEER_NON_INTERRUPTING
        ) {
            return session
                .send(
                    parts,
                    message_id,
                    delivery,
                    IncomingActivity::default(),
                    caller,
                )
                .await
                .map(|sent| sent.admission)
                .map_err(lifecycle);
        }
        let (send, receive) = oneshot::channel();
        let admitted = Arc::new(Mutex::new(Some(send)));
        let callback = admitted.clone();
        let mut callback = Some(Arc::new(move |admission: &Admission| {
            if let Some(send) = callback.lock().expect("admission result poisoned").take() {
                let _ = send.send(Ok(admission.clone()));
            }
        })
            as parrot_runtime::agent_turn::lifecycle::AdmissionCallback);
        let core = self.clone();
        let queued_prompt = QueuedPrompt::hold(&self.queued_prompts);
        self.mutations.spawn(move || async move {
            tokio::task::yield_now().await;
            let outcome: protocol::Result<()> = async {
                loop {
                    session
                        .send_and_wait(
                            parts,
                            message_id,
                            Some(selection.clone()),
                            callback.take(),
                            core.services.lifetime.clone(),
                        )
                        .await
                        .map_err(lifecycle)?;
                    match mode.complete().map_err(invalid)? {
                        ModeCompletionOutcome::None => return Ok(()),
                        ModeCompletionOutcome::Completed(mut complete) => {
                            complete.agent_session_id =
                                core.services.root_identity.session.session_id.clone();
                            complete.message_id = Identifier::message_id().map_err(internal)?;
                            let mut event = wire::Event::new();
                            event.agent_session_id = complete.agent_session_id.clone();
                            event.set_plan_completed(complete);
                            core.publish(event).await?;
                            return Ok(());
                        }
                        ModeCompletionOutcome::Repair(diagnostic) => {
                            let mut event = wire::Event::new();
                            event.agent_session_id =
                                core.services.root_identity.session.session_id.clone();
                            event.set_agent_notice(wire::AgentNotice {
                                kind: "plan_validation_repair".into(),
                                notice: format!(
                                    "Retrying after plan validation failure: {diagnostic}"
                                ),
                                ..wire::AgentNotice::new()
                            });
                            core.publish(event).await?;
                            mode.prepare().map_err(invalid)?;
                            parts = vec![ConversationPart::Text(diagnostic)];
                            message_id = Identifier::message_id().map_err(internal)?;
                        }
                    }
                }
            }
            .await;
            if let Err(error) = outcome {
                if let Some(send) = admitted.lock().expect("admission result poisoned").take() {
                    let _ = send.send(Err(error));
                } else {
                    core.diagnostic_failure("queued_prompt_failed");
                }
            }
            let mut event = wire::Event::new();
            event.agent_session_id = core.services.root_identity.session.session_id.clone();
            event.set_mode_turn_completed(wire::ModeTurnCompleted::new());
            if core.publish(event).await.is_err() {
                core.diagnostic_failure("queued_prompt_failed");
            }
            drop(queued_prompt);
        })?;
        tokio::select! {
            biased;
            result = receive => result.map_err(internal)?,
            _ = caller.cancelled() => Err(RpcError::cancelled()),
        }
    }
    /// A raw wake (a steer while idle, a child's completion, a task notification
    /// or recovery) runs a main-agent turn that no queued prompt owns. Clients end
    /// the main agent's turn only at ModeTurnCompleted, so publish it once such a
    /// turn's drain settles.
    async fn complete_unowned_turns(
        core: Weak<Self>,
        events: Subscription,
        mut drain_state: tokio::sync::watch::Receiver<DrainState>,
    ) {
        let Some((root, lifetime, queued_prompts)) = core.upgrade().map(|core| {
            (
                core.services.root_identity.session.session_id.clone(),
                core.services.lifetime.clone(),
                core.queued_prompts.clone(),
            )
        }) else {
            return;
        };
        let observe = |open: bool, event: &wire::Event| match &event.payload {
            Some(wire::event::Payload::ModeTurnCompleted(_)) => false,
            Some(wire::event::Payload::TurnStarted(_)) if event.agent_session_id == root => true,
            Some(wire::event::Payload::TurnFailed(_)) if event.agent_session_id == root => false,
            _ => open,
        };
        let mut turn_open = false;
        loop {
            tokio::select! {
                event = events.next(lifetime.as_ref()) => match event {
                    Ok(Some(event)) => turn_open = observe(turn_open, &event),
                    _ => return,
                },
                changed = drain_state.changed() => if changed.is_err() {
                    return;
                },
            }
            if !turn_open
                || *drain_state.borrow() != DrainState::Idle
                || queued_prompts.load(Ordering::SeqCst) > 0
            {
                continue;
            }
            while let Some(event) = events.try_next() {
                turn_open = observe(turn_open, &event);
            }
            if !turn_open {
                continue;
            }
            turn_open = false;
            let Some(core) = core.upgrade() else { return };
            let mut event = wire::Event::new();
            event.agent_session_id = root.clone();
            event.set_mode_turn_completed(wire::ModeTurnCompleted::new());
            if core.publish(event).await.is_err() {
                core.diagnostic_failure("unowned_turn_completion_failed");
            }
        }
    }
    fn diagnostic_failure(&self, name: &str) {
        let mut event = DiagnosticEvent::new("session", name, DiagnosticSeverity::Error);
        event.agent_session_id = Some(self.services.root_identity.session.session_id.clone());
        event.error_code = Some("unexpected".into());
        self.services.diagnostic(&event);
    }
    async fn set_goal(
        &self,
        goal: Option<String>,
        cancellation: Arc<dyn Cancellation>,
    ) -> protocol::Result<()> {
        let (_, _, session, _) = self.selected();
        match goal {
            Some(goal) => {
                let reminder = self
                    .services
                    .templates
                    .render(
                        "goal.root-reminder",
                        &[("goal".into(), goal.into())],
                        &NeverCancelled,
                    )
                    .map_err(internal)?;
                session
                    .set_exit_reminder("goal".into(), reminder.clone(), cancellation.clone())
                    .map_err(lifecycle)?
                    .join()
                    .await
                    .map_err(lifecycle)?;
                let notice = self
                    .services
                    .templates
                    .render(
                        "goal.root-reminder-notice",
                        &[("reminder".into(), reminder.into())],
                        &NeverCancelled,
                    )
                    .map_err(internal)?;
                session
                    .send(
                        vec![ConversationPart::Text(notice)],
                        Identifier::message_id().map_err(internal)?,
                        wire::Delivery::DELIVERY_STEER,
                        IncomingActivity {
                            source: wire::InputSource::INPUT_SOURCE_NOTIFICATION,
                            ..IncomingActivity::default()
                        },
                        cancellation,
                    )
                    .await
                    .map_err(lifecycle)?;
            }
            None => {
                session
                    .clear_exit_reminder("goal".into(), cancellation)
                    .map_err(lifecycle)?
                    .join()
                    .await
                    .map_err(lifecycle)?;
            }
        }
        Ok(())
    }
}

struct StoredCore<S: RestrictableAccessSnapshot + 'static>(Arc<UserSessionCore<S>>);
impl<S: RestrictableAccessSnapshot + 'static> StoredUserSession for StoredCore<S> {
    fn model(&self) -> SessionModelSelection {
        let (model, _, _, _) = self.0.selected();
        SessionModelSelection {
            provider_id: model.canonical_model.provider.id().into(),
            canonical_model: model.canonical_model.selector(),
            selector: model.requested_selector.value.clone(),
        }
    }
    fn mode(&self) -> String {
        self.0.selected().1
    }
    fn dispose(&mut self) -> BoxFuture<'_, Result<(), SessionStoreError>> {
        Box::pin(async move {
            self.0
                .close_core()
                .await
                .map_err(SessionStoreError::failure)?;
            self.0.services.lease.close().await
        })
    }
}
impl<S: RestrictableAccessSnapshot + 'static> StoredUserSessionFactory for UserSessionFactory<S> {
    fn create(
        &self,
        lease: Arc<SessionResourceLease>,
        initialization: SessionInitialization,
    ) -> BoxFuture<'_, Result<Box<dyn StoredUserSession>, SessionStoreError>> {
        let config = self.config.clone();
        let question_clock = self.question_clock.clone();
        let event_load_progress = self.event_load_progress.clone();
        Box::pin(async move {
            let mut settled_on_error = true;
            let core = match UserSessionCore::create(
                config,
                question_clock,
                event_load_progress,
                lease.clone(),
                initialization,
                &mut settled_on_error,
            )
            .await
            {
                Ok(core) => core,
                Err(error) => {
                    if settled_on_error {
                        lease.confirm_producers_settled();
                    }
                    return Err(SessionStoreError::failure(error));
                }
            };
            let duplicate = {
                let mut pending = self.pending.lock().expect("pending sessions poisoned");
                pending.retain(|_, core| core.strong_count() > 0);
                if pending
                    .get(&core.services.id)
                    .and_then(Weak::upgrade)
                    .is_some()
                {
                    true
                } else {
                    pending.insert(core.services.id.clone(), Arc::downgrade(&core));
                    false
                }
            };
            if duplicate {
                let _ = core.close_core().await;
                return Err(SessionStoreError::failure(RpcError::new(
                    RpcCode::AlreadyExists,
                    "the user session is already created",
                )));
            }
            Ok(Box::new(StoredCore(core)) as Box<dyn StoredUserSession>)
        })
    }
}

struct HostedCloseJoin {
    receipt: Option<oneshot::Receiver<Result<(), tokio::task::JoinError>>>,
    result: Option<protocol::Result<()>>,
}
impl HostedCloseJoin {
    async fn join(&mut self) -> protocol::Result<()> {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let result = self
            .receipt
            .as_mut()
            .expect("admitted close receipt")
            .await
            .map_err(internal)
            .and_then(|joined| joined.map_err(internal));
        self.receipt = None;
        self.result = Some(result.clone());
        result
    }
}
struct HostedClose {
    result: tokio::sync::watch::Receiver<Option<protocol::Result<()>>>,
    task: Arc<AsyncMutex<HostedCloseJoin>>,
}
struct HostedCore<S: RestrictableAccessSnapshot + 'static> {
    core: Arc<UserSessionCore<S>>,
    opened: Mutex<Option<OpenedSession>>,
    closing: OnceLock<HostedClose>,
}
impl<S: RestrictableAccessSnapshot + 'static> HostedSessionFactory for UserSessionFactory<S> {
    fn bind_opened(
        &self,
        mut opened: OpenedSession,
    ) -> BoxFuture<'_, protocol::Result<Arc<dyn HostedSession>>> {
        let id = opened.initialization.id.value().to_owned();
        let pending = {
            let mut pending = self.pending.lock().expect("pending sessions poisoned");
            match pending.get(&id).and_then(Weak::upgrade) {
                Some(core) if Arc::ptr_eq(&core.services.lease, &opened.resources) => {
                    pending.remove(&id);
                    Some(core)
                }
                _ => None,
            }
        };
        Box::pin(async move {
            match pending {
                Some(core) => {
                    core.services.activation.activate();
                    Ok(Arc::new(HostedCore {
                        core,
                        opened: Mutex::new(Some(opened)),
                        closing: OnceLock::new(),
                    }) as Arc<dyn HostedSession>)
                }
                _ => {
                    let _ = opened.close().await;
                    Err(RpcError::new(
                        RpcCode::FailedPrecondition,
                        "opened session does not match its created capability",
                    ))
                }
            }
        })
    }
    fn list_modes(&self) -> Vec<String> {
        self.config.modes.list().to_vec()
    }
    fn resolve_mode(&self, mode: &str) -> protocol::Result<()> {
        self.config.modes.resolve(mode).map(|_| ()).map_err(invalid)
    }
    fn resolve_workspace(&self, directory: &Path) -> protocol::Result<ProjectWorkspace> {
        (self.config.workspace)(directory)
    }
}
impl<S: RestrictableAccessSnapshot + 'static> HostedSession for HostedCore<S> {
    fn snapshot(&self) -> wire::UserSession {
        self.core.snapshot()
    }
    fn resolve_mode(&self, mode: &str) -> protocol::Result<String> {
        self.core
            .modes
            .resolve(mode)
            .map(|mode| mode.profile().id().into())
            .map_err(invalid)
    }
    fn update(
        &self,
        model: Option<ResolvedModelSelection>,
        mode: Option<String>,
        extra_concurrent_tasks: Option<i32>,
        fast_mode: Option<bool>,
        safety_classifier_enabled: Option<bool>,
        decision_model: Option<String>,
    ) -> BoxFuture<'_, protocol::Result<()>> {
        self.core.owned_mutation(move |core| async move {
            core.update(
                model,
                mode,
                extra_concurrent_tasks,
                fast_mode,
                safety_classifier_enabled,
                decision_model,
            )
            .await
        })
    }
    fn update_selection(&self, model: ResolvedModelSelection) -> ConfigurationResult<()> {
        self.core
            .mutations
            .synchronous(|| self.core.update_model(model))
            .map_err(|error| {
                CoordinatorError::Provider(parrot_provider::sessions::Error::InvalidOperation(
                    error.to_string(),
                ))
            })
    }
    fn persist_image<'a>(
        &'a self,
        upload: protocol::ImageUpload,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<parrot_storage::artifacts::ImageArtifactMetadata>> {
        self.core
            .observe_operation(cancellation, move |core, cancellation| async move {
                core.services
                    .lease
                    .images
                    .persist(
                        std::io::Cursor::new(upload.content),
                        &upload.display_name,
                        "upload",
                        Some(&upload.media_type),
                        Some(upload.byte_length),
                        cancellation.as_ref(),
                    )
                    .map_err(RpcError::from)
            })
    }
    fn resolve_image<'a>(
        &'a self,
        id: &'a str,
        display_name: &'a str,
    ) -> BoxFuture<'a, protocol::Result<Option<parrot_storage::artifacts::ImageArtifactMetadata>>>
    {
        let id = id.to_owned();
        let display_name = display_name.to_owned();
        self.core.owned_mutation(move |core| async move {
            core.services
                .lease
                .images
                .resolve(&id, &display_name, "upload", &NeverCancelled)
                .await
                .map_err(RpcError::from)
        })
    }
    fn pending_questions(
        &self,
    ) -> protocol::Result<Vec<parrot_runtime::interactions::PendingQuestion>> {
        self.core
            .mutations
            .synchronous(|| Ok(self.core.services.questions.pending()))
    }
    fn reply_question(
        &self,
        id: &str,
        reply: parrot_runtime::interactions::QuestionReply,
    ) -> Result<(), InteractionError> {
        self.core
            .mutations
            .synchronous(|| Ok(self.core.services.questions.reply(id, reply)))
            .map_err(interaction_stopped)?
    }
    fn reject_question(&self, id: &str) -> Result<(), InteractionError> {
        self.core
            .mutations
            .synchronous(|| Ok(self.core.services.questions.reject(id)))
            .map_err(interaction_stopped)?
    }
    fn pending_permissions(&self) -> BoxFuture<'_, protocol::Result<Vec<wire::PendingPermission>>> {
        self.core.owned_mutation(|core| async move {
            Ok(core
                .services
                .permissions
                .pending()
                .await
                .iter()
                .map(|pending| {
                    map_pending_permission(pending, |target| PermissionTargetDescription {
                        path: target.path.to_string_lossy().into_owned(),
                        kind: match target.kind {
                            WriteTargetKind::File => PermissionTargetDescriptionKind::File,
                            WriteTargetKind::Directory => {
                                PermissionTargetDescriptionKind::Directory
                            }
                        },
                        scope: PermissionTargetDescriptionScope::Write,
                    })
                })
                .collect())
        })
    }
    fn reply_permission<'a>(
        &'a self,
        id: &'a str,
        choice: &'a str,
        reason: &'a str,
    ) -> BoxFuture<'a, Result<(), InteractionError>> {
        let (id, choice, reason) = (id.to_owned(), choice.to_owned(), reason.to_owned());
        let core = self.core.clone();
        let observer = self.core.mutations.observe(move || async move {
            core.services.permissions.reply(&id, &choice, &reason).await
        });
        Box::pin(async move {
            observer.await.map_err(|error| {
                InteractionError::new(
                    parrot_runtime::interactions::InteractionErrorKind::Disposed,
                    error.to_string(),
                )
            })?
        })
    }
    fn refresh_skills<'a>(
        &'a self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillSnapshot>> {
        self.core
            .observe_operation(cancellation, |core, cancellation| async move {
                let security = core
                    .selected()
                    .3
                    .selection()
                    .capture()
                    .map_err(internal)?
                    .security;
                core.services
                    .skills
                    .refresh(&security, cancellation.as_ref())
                    .await
            })
    }
    fn configure_skill<'a>(
        &'a self,
        path: &'a str,
        enabled: bool,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillMetadata>> {
        let path = path.to_owned();
        self.core
            .observe_operation(cancellation, move |core, cancellation| async move {
                let security = core
                    .selected()
                    .3
                    .selection()
                    .capture()
                    .map_err(internal)?
                    .security;
                core.services
                    .skills
                    .configure(&security, &path, enabled, cancellation.as_ref())
                    .await
            })
    }
    fn send(
        &self,
        parts: Vec<ConversationPart>,
        id: String,
        delivery: wire::Delivery,
        cancellation: Arc<dyn Cancellation>,
    ) -> BoxFuture<'_, protocol::Result<Admission>> {
        self.core.owned_mutation(move |core| async move {
            core.send(parts, id, delivery, cancellation).await
        })
    }
    fn interrupt(
        &self,
        cancellation: Arc<dyn Cancellation>,
    ) -> BoxFuture<'_, protocol::Result<()>> {
        self.core.owned_mutation(move |core| async move {
            core.selected()
                .2
                .interrupt(cancellation.as_ref())
                .await
                .map_err(lifecycle)
        })
    }
    fn compact(
        &self,
        target: Option<ContextSize>,
        cancellation: Arc<dyn Cancellation>,
    ) -> BoxFuture<'_, protocol::Result<()>> {
        self.core.owned_mutation(move |core| async move {
            core.selected()
                .2
                .compact_context(target, cancellation)
                .await
                .map(|_| ())
                .map_err(internal)
        })
    }
    fn set_goal(
        &self,
        goal: Option<String>,
        cancellation: Arc<dyn Cancellation>,
    ) -> BoxFuture<'_, protocol::Result<()>> {
        self.core
            .owned_mutation(move |core| async move { core.set_goal(goal, cancellation).await })
    }
    fn set_standing_instruction(&self, instruction: String) -> protocol::Result<()> {
        self.core.mutations.synchronous(|| {
            self.core.services.standing.update(instruction);
            Ok(())
        })
    }
    fn install_output_schema(&self, schema: OutputSchema) -> protocol::Result<()> {
        self.core.mutations.synchronous(|| {
            self.core
                .services
                .output_schema
                .install(schema)
                .map_err(invalid)
        })
    }
    fn observe_status<'a>(
        &'a self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<String>> {
        self.core
            .observe_operation(cancellation, |core, cancellation| async move {
                let (_, _, session, scope) = core.selected();
                let observed = session
                    .backend()
                    .observe_context(cancellation.as_ref())
                    .await
                    .map_err(|error| {
                        if error.is_cancelled() {
                            RpcError::cancelled()
                        } else {
                            internal(error)
                        }
                    })?;
                let status = scope
                    .get_service::<super::scope::ScopedTurnStatus<S>>()
                    .map_err(internal)?;
                let query = status.query(&observed.selection);
                let profile = status
                    .profile_prompt(&observed.selection)
                    .map_err(internal)?;
                let statistics = core
                    .services
                    .statistics
                    .get_agent_statistics(&scope.identity().session.session_id);
                let full = status
                    .factory
                    .live(
                        &query,
                        &profile,
                        Arc::new(super::scope::CapturedSnapshotSource {
                            context: observed.context,
                        }),
                        statistics.as_ref(),
                        cancellation.as_ref(),
                    )
                    .await
                    .map_err(status_error)?;
                let fast_mode = if core.services.fast_mode.is_enabled() {
                    "Fast mode: on (ChatGPT requests only; increased usage)"
                } else {
                    "Fast mode: off"
                };
                Ok([full, fast_mode.into()]
                    .into_iter()
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n"))
            })
    }
    fn listen(
        &self,
        cursor: Option<String>,
        cancellation: Arc<dyn Cancellation>,
    ) -> protocol::Result<Box<dyn SessionEventStream>> {
        let pending = self.core.owned_mutation(move |core| async move {
            let replay_core = core.clone();
            let initial_core = core.clone();
            let subscription = core
                .services
                .broker
                .listen(
                    cursor.as_deref(),
                    move |cursor| async move {
                        replay_core
                            .services
                            .lease
                            .events
                            .replay_after(&cursor)
                            .await
                            .map_err(internal)
                    },
                    move || async move {
                        let mut initial = Vec::new();
                        for scope in initial_core.registry.snapshot_scopes() {
                            initial.extend(scope.capture_snapshot_events().map_err(internal)?);
                        }
                        let root = initial_core.services.statistics.get_agent_statistics(
                            &initial_core.services.root_identity.session.session_id,
                        );
                        let mut event = wire::Event::new();
                        event.set_session_usage_snapshot(
                            initial_core.services.statistics.capture_usage(&root),
                        );
                        initial.push(event);
                        Ok::<_, RpcError>(initial)
                    },
                )
                .await?;
            Ok(Arc::new(subscription) as Arc<UserSubscription>)
        });
        Ok(Box::new(UserStream {
            pending: Some(pending),
            subscription: None,
            cancellation,
        }))
    }
    fn record_opened(&self) -> protocol::Result<()> {
        self.core.mutations.synchronous(|| {
            self.opened
                .lock()
                .expect("opened session poisoned")
                .as_ref()
                .ok_or_else(|| {
                    RpcError::new(RpcCode::Unavailable, "the user session is shutting down")
                })?
                .record_opened()
                .map_err(internal)
        })
    }
    fn write_diagnostic(&self, event: &DiagnosticEvent) {
        let _ = self.core.mutations.synchronous(|| {
            self.core.services.diagnostic(event);
            Ok(())
        });
    }
    fn close(&self) -> BoxFuture<'_, protocol::Result<()>> {
        let close = self.closing.get_or_init(|| {
            self.core.mutations.stop();
            let opened = self.opened.lock().expect("opened session poisoned").take();
            let (send, receive) = tokio::sync::watch::channel(None);
            let failed = send.clone();
            let task = match self.core.services.lease.spawn_close(move || async move {
                let result = match opened {
                    Some(mut opened) => opened.close().await.map_err(internal),
                    None => Ok(()),
                };
                let _ = send.send(Some(result));
            }) {
                Ok(receipt) => HostedCloseJoin {
                    receipt: Some(receipt),
                    result: None,
                },
                Err(error) => {
                    let error = internal(error);
                    let _ = failed.send(Some(Err(error.clone())));
                    HostedCloseJoin {
                        receipt: None,
                        result: Some(Err(error)),
                    }
                }
            };
            HostedClose {
                result: receive,
                task: Arc::new(AsyncMutex::new(task)),
            }
        });
        let mut completed = close.result.clone();
        let task = close.task.clone();
        Box::pin(async move {
            let result = loop {
                if let Some(result) = completed.borrow_and_update().clone() {
                    break result;
                }
                if let Err(error) = completed.changed().await {
                    break Err(internal(error));
                }
            };
            task.lock().await.join().await?;
            result
        })
    }
}

pub struct CatalogUserSkills<
    R: parrot_domain::contracts::filesystem::AuthorizedReadService + ?Sized,
> {
    pub catalog: Arc<SkillCatalog<R>>,
    pub reader: Arc<R>,
    pub templates: Arc<PromptTemplateCatalog>,
    pub working_directory: String,
}
struct SkillSecurity<S: RestrictableAccessSnapshot + Clone + 'static>(Arc<dyn SelectionSource<S>>);
impl<S: RestrictableAccessSnapshot + Clone + 'static> SecurityProvider for SkillSecurity<S> {
    type Snapshot = S;
    fn capture(&self) -> S {
        self.0
            .capture()
            .expect("validated scoped selection remains capturable")
            .security
            .as_ref()
            .clone()
    }
}
impl<S, R> UserSkills<S> for CatalogUserSkills<R>
where
    S: RestrictableAccessSnapshot + Clone + 'static,
    R: parrot_domain::contracts::filesystem::AuthorizedReadService<Security = S> + ?Sized + 'static,
{
    fn refresh<'a>(
        &'a self,
        security: &'a S,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillSnapshot>> {
        Box::pin(async move {
            self.catalog
                .refresh(security, cancellation)
                .await
                .map(|snapshot| snapshot.as_ref().clone())
                .map_err(skill_error)
        })
    }
    fn configure<'a>(
        &'a self,
        security: &'a S,
        path: &'a str,
        enabled: bool,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<SkillMetadata>> {
        Box::pin(async move {
            self.catalog
                .configure(path, enabled, security, cancellation)
                .await
                .map_err(skill_error)
        })
    }
    fn new_agent(
        &self,
        selection: Arc<dyn SelectionSource<S>>,
    ) -> BoxFuture<'_, PromptResult<AgentSkillBindings>> {
        Box::pin(async move {
            let skills = Arc::new(AsyncMutex::new(AgentSkills::new(
                self.catalog.clone(),
                self.reader.clone(),
                Arc::new(SkillSecurity(selection)),
                self.templates.clone(),
                self.working_directory.clone(),
            )?));
            let prompt = Arc::new(
                parrot_runtime::prompt_assembly::AgentSkillPromptProvider::new(skills.clone())
                    .await,
            );
            Ok(AgentSkillBindings { skills, prompt })
        })
    }
}
fn skill_error(
    error: OperationError<parrot_domain::contracts::filesystem::FileReadError>,
) -> RpcError {
    use parrot_domain::contracts::filesystem::FileReadErrorKind;
    match error {
        OperationError::Cancelled => RpcError::cancelled(),
        OperationError::Failed(error) => RpcError::new(
            match error.kind {
                FileReadErrorKind::Denied => RpcCode::PermissionDenied,
                FileReadErrorKind::NotFound => RpcCode::NotFound,
                FileReadErrorKind::InvalidPath | FileReadErrorKind::InvalidOperation => {
                    RpcCode::InvalidArgument
                }
                _ => RpcCode::Internal,
            },
            error.to_string(),
        ),
    }
}
fn lifecycle(error: parrot_runtime::agent_turn::lifecycle::LifecycleError) -> RpcError {
    if error.is_cancelled() {
        RpcError::cancelled()
    } else {
        internal(error)
    }
}

#[cfg(test)]
#[path = "../../../tests/composition/factory/user.rs"]
mod tests;

type UserSubscription = dyn EventSubscription<
        Event = wire::Event,
        Error = parrot_runtime::event_broker::ListenError<RpcError>,
    >;
struct UserStream {
    pending: Option<BoxFuture<'static, protocol::Result<Arc<UserSubscription>>>>,
    subscription: Option<Arc<UserSubscription>>,
    cancellation: Arc<dyn Cancellation>,
}
impl SessionEventStream for UserStream {
    fn next<'a>(
        &'a mut self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, protocol::Result<Option<wire::Event>>> {
        Box::pin(async move {
            if let Some(pending) = self.pending.as_mut() {
                let subscription = tokio::select! {
                    biased;
                    result = pending => result?,
                    _ = cancellation.cancelled() => return Err(RpcError::cancelled()),
                    _ = self.cancellation.cancelled() => return Err(RpcError::cancelled()),
                };
                self.pending = None;
                self.subscription = Some(subscription);
            }
            let subscription = self
                .subscription
                .as_ref()
                .expect("initialized user subscription");
            tokio::select! {
                biased;
                result = subscription.next(cancellation) => result.map_err(|e| match e { OperationError::Cancelled => RpcError::cancelled(), OperationError::Failed(e) => internal(e) }),
                _ = self.cancellation.cancelled() => Err(RpcError::cancelled()),
            }
        })
    }
}
