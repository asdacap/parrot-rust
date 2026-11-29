//! Agent-session tool catalog machinery owned by the composition host. Family
//! tool implementations stay in parrot-tools and parrot-mcp; this module only
//! binds them into the session catalog and adapts family DTOs.

use std::{fmt, marker::PhantomData, sync::Arc};

use parrot_domain::{
    contracts::{
        async_ops::{BoxFuture, OperationError},
        events::EventPublisher,
        filesystem::{AuthorizedMutationService, AuthorizedReadService},
        interactions::{AgentCommunication, QuestionRequester},
        runtime::{AgentRuntime, TaskController},
        security::{AccessSnapshot, InvocationScope},
        tools::{ParallelSafety, Tool},
    },
    protocol::messages::parrot::Event,
    values::tools::{ConfiguredToolDefinition, MissingToolDefinition, ToolDefinitionCatalog},
};
use parrot_foundation::template_catalog::PromptTemplateCatalog;
use parrot_storage::artifacts::{ImageArtifactMetadata, ImageArtifactRepository};
use parrot_storage::conversation::AgentHistoryView;

use parrot_mcp::McpToolOutcome;
use parrot_tools::{
    agents::{
        self, AgentSelection, AgentTool, AgentToolError, AgentToolKind, ModelSelector,
        questions::{AskTool, QuestionTool, ReplyTool},
    },
    clipboard::ClipboardCopyTool,
    files::{
        self, EditTool, FileToolError, FileToolOutcome, GlobTool, ReadImageTool, ReadTool,
        WorkspacePaths, WriteTool,
    },
    session::{self, ImageGenerationTool, ImageProvider, SessionServices, SessionTool},
    tasks_queues::{
        self, ToolFailure,
        tasks::{TaskQuery, TaskSnapshot, TaskTool, TaskToolKind, TaskUpdate},
    },
};
use parrot_tools_process::permission::{PermissionServices, RequestWritePermissionTool};
use parrot_tools_process::process::{
    ownership::{domain::CapturedProcessLauncher, inventory::YieldedShellProcess},
    tools::{CommandRequest, ProcessToolFactory, ProcessToolKind, ProcessToolServices},
};

#[derive(Clone)]
pub struct Invocation {
    pub call_id: String,
    pub assistant_sequence: i64,
    pub arguments_json: String,
    pub prompt_templates: Arc<PromptTemplateCatalog>,
    pub image_budget: Option<Arc<files::ImageBudget>>,
}

impl Invocation {
    pub fn new(
        call_id: impl Into<String>,
        arguments_json: impl Into<String>,
        templates: Arc<PromptTemplateCatalog>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            assistant_sequence: 0,
            arguments_json: arguments_json.into(),
            prompt_templates: templates,
            image_budget: None,
        }
    }
}

#[derive(Clone)]
pub struct Selection<T> {
    pub requested_model: String,
    pub scoped: T,
}

pub struct Output {
    pub text: String,
    pub image_artifacts: Vec<ImageArtifactMetadata>,
    pub steers: Vec<String>,
    pub outcome: FileToolOutcome,
    pub yielded_process: Option<YieldedShellProcess>,
    pub display_result: Option<String>,
    pub presentation: parrot_domain::contracts::tools::ToolOutputPresentation,
}

impl From<String> for Output {
    fn from(text: String) -> Self {
        Self {
            text,
            image_artifacts: Vec::new(),
            steers: Vec::new(),
            outcome: FileToolOutcome::Finished,
            yielded_process: None,
            display_result: None,
            presentation: parrot_domain::contracts::tools::ToolOutputPresentation::Bounded,
        }
    }
}
impl From<files::FileToolResult> for Output {
    fn from(result: files::FileToolResult) -> Self {
        Self {
            text: result.text,
            image_artifacts: result.image_artifacts,
            steers: result.steers,
            outcome: result.outcome,
            yielded_process: None,
            display_result: result.display_result,
            presentation: parrot_domain::contracts::tools::ToolOutputPresentation::Bounded,
        }
    }
}
impl From<parrot_tools_process::process::tools::ProcessToolResult> for Output {
    fn from(result: parrot_tools_process::process::tools::ProcessToolResult) -> Self {
        Self {
            yielded_process: result.yielded_process,
            presentation: result.presentation,
            steers: result.steers,
            ..result.text.into()
        }
    }
}
impl From<session::Output> for Output {
    fn from(result: session::Output) -> Self {
        result.text.into()
    }
}
impl From<tasks_queues::ToolOutput> for Output {
    fn from(result: tasks_queues::ToolOutput) -> Self {
        result.text.into()
    }
}

#[derive(Debug)]
pub enum Error {
    File(FileToolError),
    Process(std::io::Error),
    Agent(AgentToolError),
    Session(session::Failure),
    Permission(parrot_tools_process::permission::Failure),
    TaskQueue(ToolFailure),
    WebFetch(parrot_tools::web_fetch::FetchError),
    Definition(MissingToolDefinition),
    Mcp(parrot_mcp::McpToolError),
    Codemode(parrot_runtime::tool_settlement::ToolFailure),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(e) => e.fmt(f),
            Self::Process(e) => e.fmt(f),
            Self::Agent(e) => e.fmt(f),
            Self::Session(e) => e.fmt(f),
            Self::Permission(e) => e.fmt(f),
            Self::TaskQueue(e) => e.fmt(f),
            Self::WebFetch(e) => e.fmt(f),
            Self::Definition(e) => e.fmt(f),
            Self::Mcp(e) => e.fmt(f),
            Self::Codemode(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for Error {}
macro_rules! family_error {
    ($kind:ident, $error:ty) => {
        impl From<$error> for Error {
            fn from(error: $error) -> Self {
                Self::$kind(error)
            }
        }
    };
}
family_error!(File, FileToolError);
family_error!(Process, std::io::Error);
family_error!(Agent, AgentToolError);
family_error!(Session, session::Failure);
family_error!(Permission, parrot_tools_process::permission::Failure);
family_error!(TaskQueue, ToolFailure);
family_error!(WebFetch, parrot_tools::web_fetch::FetchError);
family_error!(Definition, MissingToolDefinition);
family_error!(Mcp, parrot_mcp::McpToolError);
family_error!(Codemode, parrot_runtime::tool_settlement::ToolFailure);

// MCP family seam. The feature crate stays catalog-free, so the host provides
// the conversions its adapter needs, in this one place.
impl From<Invocation> for parrot_mcp::McpInvocation {
    fn from(invocation: Invocation) -> Self {
        Self::new(
            invocation.call_id,
            invocation.arguments_json,
            invocation.prompt_templates,
        )
    }
}
impl From<McpToolOutcome> for Output {
    fn from(outcome: McpToolOutcome) -> Self {
        Self {
            text: outcome.text,
            image_artifacts: Vec::new(),
            steers: Vec::new(),
            outcome: FileToolOutcome::Finished,
            yielded_process: None,
            display_result: None,
            presentation: parrot_domain::contracts::tools::ToolOutputPresentation::Bounded,
        }
    }
}

impl From<Invocation> for parrot_tools::web_fetch::Invocation {
    fn from(i: Invocation) -> Self {
        Self {
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
        }
    }
}
impl From<parrot_tools::web_fetch::Output> for Output {
    fn from(result: parrot_tools::web_fetch::Output) -> Self {
        result.text.into()
    }
}

impl From<Invocation> for parrot_tools_process::permission::Invocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
        }
    }
}
impl From<parrot_tools_process::permission::Output> for Output {
    fn from(result: parrot_tools_process::permission::Output) -> Self {
        result.text.into()
    }
}

impl From<Invocation> for files::FileToolInvocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
            image_budget: i.image_budget,
        }
    }
}
impl From<Invocation> for parrot_tools_process::process::tools::ProcessInvocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
        }
    }
}
impl From<Invocation> for agents::ToolInvocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            assistant_sequence: i.assistant_sequence,
        }
    }
}
impl From<Invocation> for tasks_queues::ToolInvocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            assistant_sequence: i.assistant_sequence,
        }
    }
}
impl From<Invocation> for parrot_tools::clipboard::Invocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
        }
    }
}
impl From<Invocation> for session::Invocation {
    fn from(i: Invocation) -> Self {
        Self {
            call_id: i.call_id,
            arguments_json: i.arguments_json,
            prompt_templates: i.prompt_templates,
        }
    }
}

pub type RetainedTool<S, T> = dyn Tool<
        Definition = ConfiguredToolDefinition,
        Invocation = Invocation,
        Selection = Selection<T>,
        Security = S,
        Output = Output,
        Error = Error,
    >;

/// A factory slot retains the one tool created for this agent session. Cloning
/// its handle never creates a new tool or resets invocation-local observers.
pub struct Factory<S, T> {
    name: String,
    aliases: &'static [&'static str],
    supported: bool,
    tool: Arc<RetainedTool<S, T>>,
}
impl<S, T> Clone for Factory<S, T> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            aliases: self.aliases,
            supported: self.supported,
            tool: Arc::clone(&self.tool),
        }
    }
}
impl<S: AccessSnapshot + 'static, T: Send + 'static> Factory<S, T> {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn aliases(&self) -> &'static [&'static str] {
        self.aliases
    }
    pub fn definition(&self) -> &ConfiguredToolDefinition {
        self.tool.definition()
    }
    pub fn supports(&self) -> bool {
        self.supported
    }
    pub fn create(&self) -> Arc<RetainedTool<S, T>> {
        Arc::clone(&self.tool)
    }
}

struct Binding<U: Tool, T> {
    tool: U,
    selection: fn(&Selection<T>) -> U::Selection,
    marker: PhantomData<fn() -> T>,
}
impl<U, T> Tool for Binding<U, T>
where
    U: Tool<Definition = ConfiguredToolDefinition>,
    U::Security: Clone,
    U::Invocation: From<Invocation>,
    U::Output: Into<Output>,
    U::Error: Into<Error>,
    T: Send + Sync + 'static,
{
    type Definition = ConfiguredToolDefinition;
    type Invocation = Invocation;
    type Selection = Selection<T>;
    type Security = U::Security;
    type Output = Output;
    type Error = Error;
    fn definition(&self) -> &Self::Definition {
        self.tool.definition()
    }
    fn parallel_safety(&self, invocation: &Invocation) -> ParallelSafety {
        self.tool.parallel_safety(&invocation.clone().into())
    }
    fn enabled_after_interruption(&self) -> bool {
        self.tool.enabled_after_interruption()
    }
    fn invoke<'a>(
        &'a self,
        invocation: Invocation,
        scope: InvocationScope<'a, Self::Security, Selection<T>>,
    ) -> BoxFuture<'a, Result<Output, OperationError<Error>>> {
        let selection = (self.selection)(scope.selection());
        let scope = InvocationScope::new(scope.security().clone(), selection, scope.cancellation());
        Box::pin(async move {
            self.tool
                .invoke(invocation.into(), scope)
                .await
                .map(Into::into)
                .map_err(|e| match e {
                    OperationError::Cancelled => OperationError::Cancelled,
                    OperationError::Failed(e) => OperationError::Failed(e.into()),
                })
        })
    }
}
pub(crate) fn bind<U, T>(
    name: String,
    aliases: &'static [&'static str],
    supported: bool,
    tool: U,
    selection: fn(&Selection<T>) -> U::Selection,
) -> Factory<U::Security, T>
where
    U: Tool<Definition = ConfiguredToolDefinition> + 'static,
    U::Security: Clone,
    U::Invocation: From<Invocation>,
    U::Output: Into<Output>,
    U::Error: Into<Error>,
    T: Send + Sync + 'static,
{
    Factory {
        name,
        aliases,
        supported,
        tool: Arc::new(Binding {
            tool,
            selection,
            marker: PhantomData,
        }),
    }
}

/// Builds a factory for a tool family implemented outside this crate. Register
/// the returned factories through `Catalog::with_factories`.
pub fn extension<U, T>(
    name: impl Into<String>,
    aliases: &'static [&'static str],
    supported: bool,
    tool: U,
    selection: fn(&Selection<T>) -> U::Selection,
) -> Factory<U::Security, T>
where
    U: Tool<Definition = ConfiguredToolDefinition> + 'static,
    U::Security: Clone,
    U::Invocation: From<Invocation>,
    U::Output: Into<Output>,
    U::Error: Into<Error>,
    T: Send + Sync + 'static,
{
    bind(name.into(), aliases, supported, tool, selection)
}
use parrot_runtime::agent_turn::services::TurnSelection as RuntimeTurnSelection;
/// Binds a [`parrot_codemode::CodemodeTool`] into the family catalog. The
/// description and input schema come from the configuration; the codemode
/// runner injection happens after materialization, in the scope factory.
use parrot_runtime::tool_settlement::{SharedSecurity as RuntimeSharedSecurity, ToolHandle};

pub struct CodemodeBinding<S: AccessSnapshot + 'static> {
    tool: Arc<parrot_codemode::CodemodeTool<S>>,
    /// The assembled definition: the config schema plus the description built
    /// from the injected siblings. Set once, before the factory registers.
    definition: ConfiguredToolDefinition,
}

impl<S: AccessSnapshot + 'static> CodemodeBinding<S> {
    pub fn new(
        tool: Arc<parrot_codemode::CodemodeTool<S>>,
        definition: ConfiguredToolDefinition,
    ) -> Self {
        Self { tool, definition }
    }
}

impl<S: AccessSnapshot + 'static> Tool for CodemodeBinding<S> {
    type Definition = ConfiguredToolDefinition;
    type Invocation = Invocation;
    type Selection = RuntimeTurnSelection<S>;
    type Security = RuntimeSharedSecurity<S>;
    type Output = Output;
    type Error = Error;

    fn definition(&self) -> &ConfiguredToolDefinition {
        &self.definition
    }

    fn parallel_safety(&self, _invocation: &Invocation) -> ParallelSafety {
        ParallelSafety::Sequential
    }

    fn enabled_after_interruption(&self) -> bool {
        false
    }

    fn invoke<'a>(
        &'a self,
        invocation: Invocation,
        scope: InvocationScope<'a, RuntimeSharedSecurity<S>, RuntimeTurnSelection<S>>,
    ) -> BoxFuture<'a, Result<Output, OperationError<Error>>> {
        let runtime_invocation = parrot_runtime::tool_settlement::ToolInvocation {
            call_id: invocation.call_id,
            assistant_sequence: invocation.assistant_sequence,
            arguments_json: invocation.arguments_json,
            prompt_templates: invocation.prompt_templates,
            image_budget: invocation
                .image_budget
                .map(|budget| Arc::clone(&budget.budget)),
        };
        Box::pin(async move {
            self.tool
                .invoke(runtime_invocation, scope)
                .await
                .map(|output| Output {
                    text: output.text,
                    image_artifacts: output.image_artifacts,
                    steers: Vec::new(),
                    outcome: files::FileToolOutcome::Finished,
                    yielded_process: None,
                    display_result: output.display_result,
                    presentation: parrot_domain::contracts::tools::ToolOutputPresentation::Bounded,
                })
                .map_err(|error| match error {
                    OperationError::Cancelled => OperationError::Cancelled,
                    OperationError::Failed(failure) => {
                        OperationError::Failed(Error::Codemode(failure))
                    }
                })
        })
    }
}

/// Builds the codemode factory when the configuration declares the tool.
/// `None` hides codemode entirely: no definition means the catalog omits it.
/// Injects the runner from `handles` before registering, so construction
/// order is one-way: the other factories exist first, codemode references
/// them, nothing references codemode back. `handles` must be every catalog
/// tool except codemode itself.
pub fn codemode_factory<S, T>(
    definitions: &ToolDefinitionCatalog,
    tool: Arc<parrot_codemode::CodemodeTool<S>>,
    handles: Vec<ToolHandle<S>>,
    selection: fn(&Selection<T>) -> RuntimeTurnSelection<S>,
) -> Option<Factory<RuntimeSharedSecurity<S>, T>>
where
    S: AccessSnapshot + 'static,
    T: Send + Sync + 'static,
{
    let definition = definitions.describe("codemode").ok()?.clone();
    let siblings: Vec<parrot_codemode::DeclaredTool> = definitions
        .definitions()
        .iter()
        .filter(|(name, _)| name.as_str() != parrot_codemode::CODEMODE_TOOL_NAME)
        .filter_map(|(name, configured)| {
            Some(parrot_codemode::DeclaredTool {
                name: name.clone(),
                description: configured.description.clone(),
                parameters_json: serde_json::from_str(&configured.parameters_json).ok()?,
                output_schema: None,
            })
        })
        .collect();
    let description = parrot_codemode::build_description(&siblings, None);
    tool.inject(parrot_codemode::RunnerInjection {
        runner: Arc::new(parrot_codemode::SiblingToolRunner::new(handles)),
        siblings,
        inline_budget: None,
    });
    Some(extension::<CodemodeBinding<S>, T>(
        "codemode",
        &[],
        true,
        CodemodeBinding::new(
            tool,
            ConfiguredToolDefinition {
                description,
                parameters_json: definition.parameters_json,
            },
        ),
        selection,
    ))
}

/// Builds a definition catalog the way configuration loads one, for callers
/// that construct tool families from inline definitions.
pub fn definitions_from(
    definitions: impl IntoIterator<Item = (String, ConfiguredToolDefinition)>,
) -> ToolDefinitionCatalog {
    let mut catalog = ToolDefinitionCatalog::new(&std::collections::BTreeMap::new());
    catalog.merge(definitions);
    catalog
}

pub fn unit<T>(_: &Selection<T>) {}
pub fn scoped<T: Clone>(selection: &Selection<T>) -> T {
    selection.scoped.clone()
}
fn agent<T>(selection: &Selection<T>) -> AgentSelection {
    AgentSelection {
        requested_model: selection.requested_model.clone(),
    }
}

pub struct FileFactories<S, T> {
    read: Factory<S, T>,
    image: Factory<S, T>,
    glob: Factory<S, T>,
    write: Factory<S, T>,
    edit: Factory<S, T>,
}
impl<S: AccessSnapshot + Clone + 'static, T: Send + Sync + 'static> FileFactories<S, T> {
    pub fn new<F>(
        filesystem: F,
        paths: WorkspacePaths,
        tips: files::PathTipLedger,
        artifacts: Arc<ImageArtifactRepository>,
        maximum_image_bytes: i32,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition>
    where
        F: AuthorizedReadService<Security = S>
            + AuthorizedMutationService<Security = S>
            + Clone
            + 'static,
    {
        let tips = Arc::new(tips);
        Ok(Self {
            read: bind(
                "read".to_owned(),
                &[],
                true,
                ReadTool::new(
                    filesystem.clone(),
                    paths.clone(),
                    tips.clone(),
                    definitions.describe("read")?.clone(),
                ),
                unit,
            ),
            image: bind(
                "read_image".to_owned(),
                &[],
                true,
                ReadImageTool::new(
                    filesystem.clone(),
                    artifacts,
                    maximum_image_bytes,
                    definitions.describe("read_image")?.clone(),
                ),
                unit,
            ),
            glob: bind(
                "glob".to_owned(),
                &[],
                true,
                GlobTool::new(filesystem.clone(), definitions.describe("glob")?.clone()),
                unit,
            ),
            write: bind(
                "write".to_owned(),
                &[],
                true,
                WriteTool::new(
                    filesystem.clone(),
                    paths.clone(),
                    tips.clone(),
                    definitions.describe("write")?.clone(),
                ),
                unit,
            ),
            edit: bind(
                "edit".to_owned(),
                &[],
                true,
                EditTool::new(
                    filesystem,
                    paths,
                    tips,
                    definitions.describe("edit")?.clone(),
                ),
                unit,
            ),
        })
    }
}

pub struct ProcessFactories<S, T>([Factory<S, T>; 4]);
impl<S: AccessSnapshot + Clone + 'static, T: Send + Sync + 'static> ProcessFactories<S, T> {
    pub fn new<L>(
        services: Arc<ProcessToolServices<L>>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition>
    where
        L: CapturedProcessLauncher<Request = CommandRequest, Security = S> + 'static,
    {
        let create = |kind: ProcessToolKind| {
            Ok(bind(
                kind.name().to_owned(),
                kind.aliases(),
                true,
                ProcessToolFactory::new(kind, services.clone(), definitions)?.create(),
                unit,
            ))
        };
        Ok(Self([
            create(ProcessToolKind::ExecCommand)?,
            create(ProcessToolKind::WriteStdin)?,
            create(ProcessToolKind::InterruptProcess)?,
            create(ProcessToolKind::Monitor)?,
        ]))
    }
}

pub struct AgentFactories<S, T> {
    question: Factory<S, T>,
    ask: Factory<S, T>,
    reply: Factory<S, T>,
    spawn: Factory<S, T>,
    send: Factory<S, T>,
    interrupt: Factory<S, T>,
    status: Factory<S, T>,
    wait: Factory<S, T>,
}
pub struct AgentServices<R, M, Q, A> {
    pub runtime: Arc<R>,
    pub models: Arc<M>,
    pub questions: Arc<Q>,
    pub communication: Arc<A>,
    pub agent_depth: i32,
    /// False when the user session cannot prompt its user. Tools that wait on a
    /// user answer are then omitted from the catalog instead of blocking.
    pub interactive: bool,
    pub templates: Arc<PromptTemplateCatalog>,
    pub allow_parent: bool,
}
impl<S: AccessSnapshot + Clone + 'static, T: Send + Sync + 'static> AgentFactories<S, T> {
    pub fn new<R, M, Q, A>(
        services: AgentServices<R, M, Q, A>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, Error>
    where
        R: AgentRuntime<
                Security = S,
                SpawnRequest = agents::SpawnRequest,
                SpawnResult = agents::SpawnResult,
                SendRequest = agents::SendRequest,
                SendResult = agents::SendResult,
                InterruptRequest = agents::NamedRequest,
                InterruptResult = (),
                StatusRequest = agents::NamedRequest,
                StatusResult = agents::status::StatusSnapshot,
                WaitRequest = agents::input::WaitInput,
                WaitResult = String,
                Error = AgentToolError,
            > + 'static,
        M: ModelSelector + 'static,
        Q: QuestionRequester<Error = AgentToolError> + 'static,
        A: AgentCommunication<Error = AgentToolError> + 'static,
    {
        let definition = |name| {
            definitions
                .describe(name)
                .cloned()
                .map_err(Error::Definition)
        };
        let create = |kind: AgentToolKind| -> Result<Factory<S, T>, Error> {
            let mut configured = definition(kind.name())?;
            if kind == AgentToolKind::Send {
                configured = agents::send_definition(
                    configured,
                    services.allow_parent,
                    &services.templates,
                )?;
            }
            Ok(bind(
                kind.name().to_owned(),
                &[],
                true,
                AgentTool::new(
                    kind,
                    configured,
                    services.runtime.clone(),
                    services.models.clone(),
                    services.templates.clone(),
                    services.allow_parent,
                ),
                agent,
            ))
        };
        Ok(Self {
            question: bind(
                "question".to_owned(),
                &[],
                services.interactive && services.agent_depth == 0,
                QuestionTool::<_, S>::new(
                    definition("question")?,
                    services.questions,
                    services.templates.clone(),
                ),
                agent,
            ),
            ask: bind(
                "ask".to_owned(),
                &[],
                true,
                AskTool::<_, S>::new(
                    definition("ask")?,
                    services.communication.clone(),
                    services.templates.clone(),
                ),
                agent,
            ),
            reply: bind(
                "reply".to_owned(),
                &[],
                true,
                ReplyTool::<_, S>::new(
                    definition("reply")?,
                    services.communication,
                    services.templates.clone(),
                ),
                agent,
            ),
            spawn: create(AgentToolKind::Spawn)?,
            send: create(AgentToolKind::Send)?,
            interrupt: create(AgentToolKind::Interrupt)?,
            status: create(AgentToolKind::Status)?,
            wait: create(AgentToolKind::Wait)?,
        })
    }
}

pub struct SessionFactories<S, T> {
    image: Factory<S, T>,
    checkpoint: Factory<S, T>,
    set_reminder: Factory<S, T>,
    clear_reminder: Factory<S, T>,
    status: Factory<S, T>,
    compact: Factory<S, T>,
    permission: Factory<S, T>,
    progress: Factory<S, T>,
}
pub struct SessionBindings<C, I, P, F> {
    pub control: Arc<C>,
    pub images: Arc<I>,
    pub permission: Arc<P>,
    pub filesystem: Arc<F>,
    pub agent_depth: i32,
    /// False when the user session cannot prompt its user. A write-permission
    /// request would be rejected before it reached anyone, so the tool is omitted.
    pub interactive: bool,
}
impl<S: AccessSnapshot + Clone + 'static, T: Clone + Send + Sync + 'static> SessionFactories<S, T> {
    pub fn new<C, I, P, F>(
        services: SessionBindings<C, I, P, F>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition>
    where
        C: SessionServices<Security = S, Selection = T> + 'static,
        I: ImageProvider<Security = S, Selection = T> + 'static,
        P: PermissionServices<Security = S, Selection = T> + 'static,
        F: AuthorizedReadService<Security = S> + AuthorizedMutationService<Security = S> + 'static,
    {
        let create = |kind: session::Kind| {
            Ok(bind(
                kind.name().to_owned(),
                &[],
                true,
                SessionTool::new(
                    kind,
                    definitions.describe(kind.name())?.clone(),
                    services.control.clone(),
                ),
                scoped,
            ))
        };
        Ok(Self {
            image: bind(
                "imagegen".to_owned(),
                &[],
                true,
                ImageGenerationTool::new(
                    definitions.describe("imagegen")?.clone(),
                    services.images,
                    services.filesystem,
                ),
                scoped,
            ),
            checkpoint: create(session::Kind::SetCheckpoint)?,
            set_reminder: create(session::Kind::SetExitReminder)?,
            clear_reminder: create(session::Kind::ClearExitReminder)?,
            status: create(session::Kind::Status)?,
            compact: create(session::Kind::CompactContext)?,
            progress: create(session::Kind::Progress)?,
            permission: bind(
                "request_write_permission".to_owned(),
                &[],
                services.interactive && services.agent_depth == 0,
                RequestWritePermissionTool::new(
                    definitions.describe("request_write_permission")?.clone(),
                    services.permission,
                ),
                scoped,
            ),
        })
    }
}

pub struct ClipboardFactories<S, T> {
    clipboard: Factory<S, T>,
}
pub struct ClipboardServices<P> {
    pub history: AgentHistoryView,
    pub publisher: Arc<P>,
    /// False when the user session cannot prompt its user. A clipboard write is
    /// a user-facing effect, so the tool is omitted for non-interactive sessions.
    pub interactive: bool,
    pub agent_depth: i32,
}
impl<S: AccessSnapshot + Clone + 'static, T: Clone + Send + Sync + 'static>
    ClipboardFactories<S, T>
{
    pub fn new<P>(
        services: ClipboardServices<P>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition>
    where
        P: EventPublisher<Event = Event> + 'static,
        P::Error: fmt::Display,
    {
        Ok(Self {
            clipboard: bind(
                "clipboard_copy".to_owned(),
                &[],
                services.interactive && services.agent_depth == 0,
                ClipboardCopyTool::new(
                    definitions.describe("clipboard_copy")?.clone(),
                    services.history,
                    services.publisher,
                ),
                unit,
            ),
        })
    }

    pub fn clipboard(&self) -> &Factory<S, T> {
        &self.clipboard
    }
}

pub struct TaskQueueFactories<S, T> {
    set: Factory<S, T>,
    get: Factory<S, T>,
}
pub struct TaskQueueServices<C, F> {
    pub tasks: Arc<C>,
    pub filesystem: Arc<F>,
}
impl<S: AccessSnapshot + Clone + 'static, T: Clone + Send + Sync + 'static>
    TaskQueueFactories<S, T>
{
    pub fn new<C, F>(
        services: TaskQueueServices<C, F>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition>
    where
        C: TaskController<
                Update = TaskUpdate<T>,
                Query = TaskQuery,
                Snapshot = TaskSnapshot,
                Error = ToolFailure,
            > + 'static,
        F: AuthorizedReadService<Security = S> + 'static,
    {
        let task = |kind| {
            Ok(bind(
                TaskToolKind::name(kind).to_owned(),
                &[],
                true,
                TaskTool::<_, _, T>::new(
                    kind,
                    definitions,
                    services.tasks.clone(),
                    services.filesystem.clone(),
                )?,
                scoped,
            ))
        };
        Ok(Self {
            set: task(TaskToolKind::Set)?,
            get: task(TaskToolKind::Get)?,
        })
    }
}

pub struct WebFetchFactory<S, T>(Factory<S, T>);
impl<S: AccessSnapshot + Clone + 'static, T: Clone + Send + Sync + 'static> WebFetchFactory<S, T> {
    pub fn new(
        fetcher: Arc<parrot_tools::web_fetch::WebFetcher>,
        definitions: &ToolDefinitionCatalog,
    ) -> Result<Self, MissingToolDefinition> {
        Ok(Self(bind(
            "web_fetch".to_owned(),
            &[],
            true,
            parrot_tools::web_fetch::WebFetchTool::<S, T>::new(
                fetcher,
                definitions.describe("web_fetch")?.clone(),
            ),
            scoped,
        )))
    }
}

pub struct Catalog<S, T> {
    factories: Vec<Factory<S, T>>,
}
impl<S: AccessSnapshot + 'static, T: Send + 'static> Catalog<S, T> {
    pub fn new(
        process: ProcessFactories<S, T>,
        agents: AgentFactories<S, T>,
        files: FileFactories<S, T>,
        session: SessionFactories<S, T>,
        tasks: TaskQueueFactories<S, T>,
        web: WebFetchFactory<S, T>,
        clipboard: ClipboardFactories<S, T>,
    ) -> Self {
        let [exec, stdin, interrupt_process, monitor] = process.0;
        let factories = vec![
            exec,
            stdin,
            interrupt_process,
            monitor,
            agents.question,
            agents.ask,
            agents.reply,
            files.read,
            files.image,
            session.image,
            files.glob,
            files.write,
            files.edit,
            web.0,
            agents.spawn,
            tasks.set,
            tasks.get,
            session.checkpoint,
            session.set_reminder,
            session.clear_reminder,
            agents.send,
            agents.interrupt,
            agents.status,
            agents.wait,
            session.status,
            session.compact,
            session.permission,
            session.progress,
            clipboard.clipboard,
        ];
        Self { factories }
    }
    /// Appends factories beyond the built-in families, keeping their provider
    /// order after the built-ins.
    pub fn with_factories(mut self, factories: impl IntoIterator<Item = Factory<S, T>>) -> Self {
        self.factories.extend(factories);
        self
    }
    pub fn factories(&self) -> &[Factory<S, T>] {
        &self.factories
    }
}
