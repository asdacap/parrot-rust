//! Catalog adapter tests. Fixture family services are synthetic, NOT production host/security proof.
//! The real retained families/catalog are assembled; fixture data is adapted from frozen
//! 4674a72 tests/catalog/{support.rs,binding.rs}, SHA256 cf1f4d66d8ef0311d888d8f779ab1dd8c03c3dbcd26a0341a0a26925d927dc98 / 957d1d320266733bfb89aa8a045883f5ad885862f1b3e60bffc76fc49750b7e9.
use super::*;

#[allow(dead_code)]
mod fixture_support {
    use super::{InvocationSelection, SharedSecurity};
    // Deterministic catalog-binding fixtures, not filesystem policy or host adapters.

    use std::{
        collections::BTreeMap,
        io,
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Instant, SystemTime},
    };

    use parrot_domain::{
        contracts::{
            async_ops::{
                BoxFuture, Cancellation, Cancelled, Clock, OperationError, OperationResult,
            },
            filesystem::{
                AuthorizedMutationService, AuthorizedReadService, BoundRead, EntryKind,
                FileMetadata, FileReadError, FileReadErrorKind, LinkPolicy, MutationRead,
                MutationRequest, MutationTarget, ReadRequest,
            },
            interactions::{
                AgentAskReply, AgentCommunication, QuestionDefinition, QuestionReply,
                QuestionReplyKind, QuestionRequester,
            },
            paths::{ResolvedRead, RootOrigin, SelectedSessionRoot},
            runtime::{AgentRuntime, TaskController},
            security::AccessSnapshot,
        },
        values::{
            activity::{AgentSessionActivitySnapshot, DrainState},
            agent_tasks::{Task, TaskSetResponse, TaskView},
            tools::WriteTargetKind,
        },
    };
    use parrot_provider::image_generation::{ImageGenerationRequest, ImageGenerationResult};
    use parrot_storage::{
        artifacts::{ImageArtifactRepository, ImageArtifactStore},
        database::SessionDatabase,
    };
    use parrot_tools::{
        agents::{
            AgentToolError, ModelSelector, NamedRequest, SendRequest, SendResult, SpawnRequest,
            SpawnResult, input::WaitInput, status::StatusSnapshot,
        },
        session::{Failure, ImageProvider, SessionServices},
        tasks_queues::{
            ToolFailure,
            tasks::{TaskDetail, TaskQuery, TaskSnapshot, TaskUpdate},
        },
    };
    use parrot_tools_process::permission::{
        Failure as PermissionFailure, PermissionReply, PermissionServices, WriteTarget,
    };
    use parrot_tools_process::process::{
        ownership::{
            domain::CapturedProcessLauncher,
            execution::{Execution, ProcessLifetime},
            managed::{CompletionMessage, CompletionSink, ProcessDiagnostic, ProcessDiagnostics},
            monitor::{MonitorEvent, MonitorIdentity, MonitorReport, MonitorSink},
            owner::{ProcessAgent, ShellProcessOwner},
        },
        tools::{
            CommandRequest, ProcessResolver, ProcessToolServices, ProcessWorkspace,
            ResolvedProcess, SteerSignal,
        },
    };

    pub const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0,
        0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, 0x49, 0x44,
        0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0, 5, 0, 1, 0xff, 0x89, 0x99,
        0x3d, 0x1d, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Security {
        pub id: i32,
    }
    impl AccessSnapshot for Security {
        type Error = String;
        fn check_read(&self, _: &ResolvedRead) -> Result<(), Self::Error> {
            Err(format!(
                "fixture snapshot {} does not authorize physical reads",
                self.id
            ))
        }
        fn check_write(&self, _: &Path) -> Result<(), Self::Error> {
            Err(format!(
                "fixture snapshot {} does not authorize physical writes",
                self.id
            ))
        }
    }
    pub type Snapshot = SharedSecurity<Security>;
    pub type Selection = InvocationSelection<Security>;

    struct NoProcessDiagnostics;
    impl ProcessDiagnostics for NoProcessDiagnostics {
        fn write(&self, _: ProcessDiagnostic) {}
    }

    pub struct NoCancel;
    impl Cancellation for NoCancel {
        fn is_cancelled(&self) -> bool {
            false
        }
        fn cancelled(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Call {
        pub operation: &'static str,
        pub detail: String,
        pub security_id: Option<i32>,
        pub selection_id: Option<i32>,
    }
    pub struct State {
        pub calls: Vec<Call>,
        pub files: BTreeMap<PathBuf, Vec<u8>>,
        pub tasks: Vec<Task>,
        pub task_boundary: Option<(i64, String)>,
        pub reminders: BTreeMap<String, String>,
        pub progress: parrot_domain::values::progress::ProgressSnapshot,
        pub launches: Vec<(CommandRequest, i32)>,
        pub now: Instant,
        pub image_bytes: Vec<u8>,
    }
    impl Default for State {
        fn default() -> Self {
            Self {
                calls: Vec::new(),
                files: [
                    ("file.txt".into(), b"alpha\nbeta".to_vec()),
                    ("old.txt".into(), b"old".to_vec()),
                    ("pixel.png".into(), PNG.to_vec()),
                ]
                .into(),
                tasks: Vec::new(),
                task_boundary: None,
                reminders: BTreeMap::new(),
                progress: parrot_domain::values::progress::ProgressSnapshot::new("catalog".into()),
                launches: Vec::new(),
                now: Instant::now(),
                image_bytes: PNG.to_vec(),
            }
        }
    }
    #[derive(Clone, Default)]
    pub struct Services {
        pub state: Arc<Mutex<State>>,
    }
    impl Services {
        pub fn calls(&self) -> Vec<Call> {
            self.state.lock().unwrap().calls.clone()
        }
        pub fn record(
            &self,
            operation: &'static str,
            detail: impl Into<String>,
            security_id: Option<i32>,
            selection_id: Option<i32>,
        ) {
            self.state.lock().unwrap().calls.push(Call {
                operation,
                detail: detail.into(),
                security_id,
                selection_id,
            });
        }
        fn target(request: &MutationRequest) -> MutationTarget {
            MutationTarget {
                physical_path: request.requested.clone(),
                display_path: request.requested.to_string_lossy().into(),
            }
        }
    }
    fn cancelled<E>(cancellation: &dyn Cancellation) -> OperationResult<(), E> {
        cancellation.check().map_err(|_| OperationError::Cancelled)
    }
    fn metadata(path: &Path, kind: EntryKind) -> FileMetadata {
        FileMetadata {
            lexical_path: path.into(),
            physical_path: path.into(),
            kind,
            hidden: false,
        }
    }
    fn missing() -> FileReadError {
        FileReadError::new(FileReadErrorKind::NotFound, "fixture file missing")
    }

    impl AuthorizedReadService for Services {
        type Security = Snapshot;
        fn inspect<'a>(
            &'a self,
            path: &'a Path,
            links: LinkPolicy,
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<FileMetadata, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "inspect",
                    format!("{} {links:?}", path.display()),
                    Some(snapshot.0.id),
                    None,
                );
                if path == Path::new(".") || path == Path::new("dir") {
                    return Ok(metadata(path, EntryKind::Directory));
                }
                if self.state.lock().unwrap().files.contains_key(path) {
                    Ok(metadata(path, EntryKind::Regular))
                } else {
                    Err(OperationError::Failed(missing()))
                }
            })
        }
        fn list_directory<'a>(
            &'a self,
            path: &'a Path,
            links: LinkPolicy,
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<Vec<FileMetadata>, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "list_directory",
                    format!("{} {links:?}", path.display()),
                    Some(snapshot.0.id),
                    None,
                );
                Ok(vec![metadata(Path::new("file.txt"), EntryKind::Regular)])
            })
        }
        fn read<'a>(
            &'a self,
            request: &'a ReadRequest,
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<BoundRead, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("read", format!("{request:?}"), Some(snapshot.0.id), None);
                let bytes = self
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .get(&request.requested)
                    .cloned()
                    .ok_or_else(|| OperationError::Failed(missing()))?;
                if request
                    .max_bytes
                    .is_some_and(|maximum| bytes.len() > maximum)
                {
                    return Err(OperationError::Failed(FileReadError::new(
                        FileReadErrorKind::TooLarge,
                        "fixture read limit",
                    )));
                }
                Ok(BoundRead {
                    lexical_path: request.requested.clone(),
                    physical_path: request
                        .expected_physical
                        .clone()
                        .unwrap_or_else(|| request.requested.clone()),
                    bytes,
                })
            })
        }
    }
    impl AuthorizedMutationService for Services {
        type Security = Snapshot;
        fn inspect_for_mutation<'a>(
            &'a self,
            request: &'a MutationRequest,
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<MutationTarget, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "mutation_inspect",
                    format!("{request:?}"),
                    Some(snapshot.0.id),
                    None,
                );
                Ok(Self::target(request))
            })
        }
        fn read_for_mutation<'a>(
            &'a self,
            request: &'a MutationRequest,
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<MutationRead, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "mutation_read",
                    format!("{request:?}"),
                    Some(snapshot.0.id),
                    None,
                );
                let bytes = self
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .get(&request.requested)
                    .cloned();
                if bytes.is_none() && !request.create {
                    return Err(OperationError::Failed(missing()));
                }
                Ok(MutationRead {
                    target: Self::target(request),
                    bytes,
                })
            })
        }
        fn write_for_mutation<'a>(
            &'a self,
            request: &'a MutationRequest,
            bytes: &'a [u8],
            snapshot: &'a Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<MutationTarget, FileReadError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "mutation_write",
                    format!("{request:?} {bytes:?}"),
                    Some(snapshot.0.id),
                    None,
                );
                self.state
                    .lock()
                    .unwrap()
                    .files
                    .insert(request.requested.clone(), bytes.to_vec());
                Ok(Self::target(request))
            })
        }
    }

    impl ModelSelector for Services {
        fn resolve(&self, selector: &str) -> Result<String, AgentToolError> {
            self.record("model", selector, None, None);
            Ok(selector.into())
        }
    }
    impl AgentRuntime for Services {
        type Security = Snapshot;
        type SpawnRequest = SpawnRequest;
        type SpawnResult = SpawnResult;
        type SendRequest = SendRequest;
        type SendResult = SendResult;
        type InterruptRequest = NamedRequest;
        type InterruptResult = ();
        type StatusRequest = NamedRequest;
        type StatusResult = StatusSnapshot;
        type WaitRequest = WaitInput;
        type WaitResult = String;
        type Error = AgentToolError;
        fn spawn<'a>(
            &'a self,
            request: SpawnRequest,
            security: Snapshot,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<SpawnResult, AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("spawn", format!("{request:?}"), Some(security.0.id), None);
                Ok(SpawnResult {
                    name: request.input.name,
                    depth: 1,
                    output_path: "catalog/child/output.txt".into(),
                })
            })
        }
        fn send<'a>(
            &'a self,
            request: SendRequest,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<SendResult, AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("send", format!("{request:?}"), None, None);
                Ok(SendResult {
                    name: request.input.name,
                    message_id: "catalog-message".into(),
                    follow_up: false,
                })
            })
        }
        fn interrupt<'a>(
            &'a self,
            request: NamedRequest,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<(), AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("interrupt", request.name, None, None);
                Ok(())
            })
        }
        fn status(&self, request: NamedRequest) -> Result<StatusSnapshot, AgentToolError> {
            self.record("agent_status", &request.name, None, None);
            Ok(StatusSnapshot {
                session_id: "catalog-child".into(),
                name: request.name,
                output_path: "catalog/child/output.txt".into(),
                activity: AgentSessionActivitySnapshot {
                    state: DrainState::Idle,
                    current_tool: None,
                    request_session_duration: None,
                    current_provider_request_duration: None,
                    last_provider_request_duration: None,
                    latest_provider_activity_age: None,
                    terminal_outcome: None,
                    recent: Box::new([]),
                },
                children: Vec::new(),
                processes: Vec::new(),
            })
        }
        fn wait<'a>(
            &'a self,
            request: WaitInput,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<String, AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("wait", format!("{request:?}"), None, None);
                Ok("wait interrupted".into())
            })
        }
    }
    impl QuestionRequester for Services {
        type Error = AgentToolError;
        fn ask<'a>(
            &'a self,
            questions: Vec<QuestionDefinition>,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<QuestionReply, AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("question", format!("{questions:?}"), None, None);
                Ok(QuestionReply {
                    kind: QuestionReplyKind::Answered,
                    answers: questions.iter().map(|_| "catalog answer".into()).collect(),
                })
            })
        }
    }
    impl AgentCommunication for Services {
        type Error = AgentToolError;
        fn ask<'a>(
            &'a self,
            name: &'a str,
            message: String,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<AgentAskReply, AgentToolError>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("ask", format!("{name} {message}"), None, None);
                Ok(AgentAskReply::Replied("catalog reply".into()))
            })
        }
        fn reply(&self, request_id: &str, message: String) -> Result<(), AgentToolError> {
            self.record("reply", format!("{request_id} {message}"), None, None);
            Ok(())
        }
    }

    impl SessionServices for Services {
        type Security = Snapshot;
        type Selection = Selection;
        fn set_reminder<'a>(
            &'a self,
            title: &'a str,
            description: &'a str,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<(), Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("set_reminder", format!("{title} {description}"), None, None);
                self.state
                    .lock()
                    .unwrap()
                    .reminders
                    .insert(title.into(), description.into());
                Ok(())
            })
        }
        fn clear_reminder<'a>(
            &'a self,
            title: &'a str,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<bool, Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("clear_reminder", title, None, None);
                Ok(self.state.lock().unwrap().reminders.remove(title).is_some())
            })
        }
        fn update_progress<'a>(
            &'a self,
            update: parrot_domain::values::progress::ProgressUpdate,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<bool, Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record("progress", format!("{update:?}"), None, None);
                self.state
                    .lock()
                    .unwrap()
                    .progress
                    .apply(update)
                    .map_err(|error| {
                        OperationError::Failed(Failure::new(
                            parrot_tools::session::FailureKind::Argument,
                            error.to_string(),
                        ))
                    })
            })
        }
        fn reminder_titles(&self) -> BoxFuture<'_, Vec<String>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .unwrap()
                    .reminders
                    .keys()
                    .cloned()
                    .collect()
            })
        }
        fn runtime_status<'a>(
            &'a self,
            selection: &'a Selection,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<String, Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "runtime_status",
                    "catalog runtime",
                    None,
                    Some(selection.turn.profile.maximum_requests),
                );
                Ok("catalog runtime".into())
            })
        }
        fn statistics_status<'a>(
            &'a self,
            selection: &'a Selection,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<String, Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "statistics_status",
                    "catalog statistics",
                    None,
                    Some(selection.turn.profile.maximum_requests),
                );
                Ok("catalog statistics".into())
            })
        }
    }
    impl ImageProvider for Services {
        type Selection = Selection;
        type Security = Snapshot;
        fn generate<'a>(
            &'a self,
            selection: &'a Selection,
            request: ImageGenerationRequest,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<ImageGenerationResult, Failure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "image_generate",
                    format!("{request:?}"),
                    None,
                    Some(selection.turn.profile.maximum_requests),
                );
                Ok(ImageGenerationResult {
                    data: self.state.lock().unwrap().image_bytes.clone(),
                })
            })
        }
    }
    impl PermissionServices for Services {
        type Security = Snapshot;
        type Selection = Selection;
        fn resolve_target(&self, requested: &str) -> Result<WriteTarget, PermissionFailure> {
            self.record("permission_target", requested, None, None);
            Ok(WriteTarget {
                path: requested.into(),
                kind: WriteTargetKind::File,
            })
        }
        fn allows_write(&self, snapshot: &Snapshot, target: &WriteTarget) -> bool {
            self.record(
                "permission_allows",
                target.path.display().to_string(),
                Some(snapshot.0.id),
                None,
            );
            false
        }
        fn is_read_only(&self, snapshot: &Snapshot) -> bool {
            self.record("permission_read_only", "false", Some(snapshot.0.id), None);
            false
        }
        fn request<'a>(
            &'a self,
            reason: &'a str,
            targets: Vec<WriteTarget>,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<PermissionReply, PermissionFailure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "permission_request",
                    format!("{reason} {targets:?}"),
                    None,
                    None,
                );
                Ok(PermissionReply::Granted)
            })
        }
    }
    impl TaskController for Services {
        type Update = TaskUpdate<Selection>;
        type Query = TaskQuery;
        type Snapshot = TaskSnapshot;
        type Error = ToolFailure;
        fn lookup_accepted<'a>(
            &'a self,
            identity: &'a parrot_domain::values::agent_tasks::TaskCallIdentity,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<Option<TaskSetResponse>, ToolFailure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                let state = self.state.lock().unwrap();
                Ok(state
                    .task_boundary
                    .as_ref()
                    .filter(|(sequence, call_id)| {
                        *sequence == identity.assistant_sequence && *call_id == identity.call_id
                    })
                    .map(|_| TaskSetResponse {
                        accepted_count: state.tasks.len(),
                        text: format!("accepted {} tasks", state.tasks.len()),
                    }))
            })
        }
        fn update<'a>(
            &'a self,
            update: TaskUpdate<Selection>,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, OperationResult<TaskSetResponse, ToolFailure>> {
            Box::pin(async move {
                cancelled(cancellation)?;
                self.record(
                    "task_update",
                    format!("{:?}", update.tasks),
                    None,
                    Some(update.selection.turn.profile.maximum_requests),
                );
                let mut state = self.state.lock().unwrap();
                state.tasks = update.tasks;
                state.task_boundary = Some((
                    update.history_boundary.assistant_sequence,
                    update.history_boundary.call_id,
                ));
                Ok(TaskSetResponse {
                    accepted_count: state.tasks.len(),
                    text: format!("accepted {} tasks", state.tasks.len()),
                })
            })
        }
        fn snapshot(&self, query: TaskQuery) -> BoxFuture<'_, Result<TaskSnapshot, ToolFailure>> {
            Box::pin(async move {
                self.record("task_snapshot", format!("{query:?}"), None, None);
                let state = self.state.lock().unwrap();
                let detail = query
                    .name
                    .as_ref()
                    .and_then(|name| state.tasks.iter().find(|task| &task.name == name))
                    .map(|task| TaskDetail {
                        task: task.clone(),
                        agent_name: Some("catalog-worker".into()),
                        assigned_to: None,
                    });
                Ok(TaskSnapshot {
                    tasks: state
                        .tasks
                        .iter()
                        .cloned()
                        .map(|task| TaskView {
                            task,
                            assigned_to: None,
                        })
                        .collect(),
                    detail,
                })
            })
        }
    }
    impl Clock for Services {
        fn now(&self) -> Instant {
            self.state.lock().unwrap().now
        }
        fn utc_now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH
        }
        fn sleep_until<'a>(
            &'a self,
            deadline: Instant,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, Result<(), Cancelled>> {
            Box::pin(async move {
                cancellation.check()?;
                self.record("clock_sleep", format!("{deadline:?}"), None, None);
                self.state.lock().unwrap().now = deadline;
                Ok(())
            })
        }
    }

    #[derive(Clone)]
    pub struct RejectingLauncher {
        pub services: Services,
    }
    impl CapturedProcessLauncher for RejectingLauncher {
        type Request = CommandRequest;
        type Security = Snapshot;
        fn launch(
            &self,
            request: CommandRequest,
            security: Snapshot,
            _: Arc<ProcessLifetime>,
        ) -> BoxFuture<'_, io::Result<Arc<dyn Execution>>> {
            Box::pin(async move {
                self.services.record(
                    "process_launch",
                    format!("{request:?}"),
                    Some(security.0.id),
                    None,
                );
                self.services
                    .state
                    .lock()
                    .unwrap()
                    .launches
                    .push((request, security.0.id));
                Err(io::Error::other(
                    "catalog launcher rejected synthetic command",
                ))
            })
        }
    }
    impl ProcessWorkspace for Services {
        fn root(&self) -> &str {
            "/catalog/workspace"
        }
        fn resolves_to_root(&self, target: &str) -> bool {
            target == self.root()
        }
    }
    impl ProcessResolver for Services {
        fn resolve(&self, address: &str) -> io::Result<ResolvedProcess> {
            self.record("process_resolve", address, None, None);
            Err(io::Error::other("catalog process route missing"))
        }
    }
    impl CompletionSink for Services {
        fn send<'a>(
            &'a self,
            message: &'a CompletionMessage,
            cancellation: &'a dyn Cancellation,
        ) -> BoxFuture<'a, io::Result<()>> {
            Box::pin(async move {
                cancellation
                    .check()
                    .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
                self.record("process_completion", message.text.clone(), None, None);
                Ok(())
            })
        }
    }
    impl MonitorSink for Services {
        fn render_event(&self, identity: &MonitorIdentity, lines: &str) -> io::Result<String> {
            Ok(format!("{}: {lines}", identity.name))
        }
        fn persist_event<'a>(
            &'a self,
            text: String,
            _: &'a dyn Cancellation,
        ) -> BoxFuture<'a, io::Result<String>> {
            Box::pin(async move {
                self.record("monitor_persist", text, None, None);
                Err(io::Error::other(
                    "catalog fixture does not persist monitor events",
                ))
            })
        }
        fn send_event<'a>(
            &'a self,
            event: MonitorEvent,
            _: &'a dyn Cancellation,
        ) -> BoxFuture<'a, io::Result<()>> {
            Box::pin(async move {
                self.record("monitor_event", format!("{event:?}"), None, None);
                Ok(())
            })
        }
        fn observe_failed(&self, identity: &MonitorIdentity, failure: &io::Error) {
            self.record(
                "monitor_failure",
                format!("{} {failure}", identity.name),
                None,
                None,
            );
        }
        fn render_completion(
            &self,
            identity: &MonitorIdentity,
            report: &MonitorReport,
        ) -> io::Result<String> {
            Ok(format!("{}: {report:?}", identity.name))
        }
    }
    impl Services {
        pub fn process_services(&self) -> Arc<ProcessToolServices<RejectingLauncher>> {
            let owner = Arc::new(
                ShellProcessOwner::new(
                    "catalog-process-owner",
                    None,
                    Arc::new(self.clone()),
                    Arc::new(NoProcessDiagnostics),
                )
                .unwrap(),
            );
            Arc::new(ProcessToolServices {
                owner,
                agent: ProcessAgent {
                    session_id: "catalog-agent".into(),
                    name: "catalog".into(),
                    parent_session_id: String::new(),
                    parent_name: String::new(),
                    depth: 0,
                },
                launcher: Arc::new(RejectingLauncher {
                    services: self.clone(),
                }),
                resolver: Arc::new(self.clone()),
                workspace: Arc::new(self.clone()),
                read_only_prefixes: vec!["printf".into()],
                exec_command_yield_after: std::time::Duration::from_secs(10),
                exec_command_policy: Arc::new(
                    parrot_tools_process::process::tools::ExecCommandPolicy::new(true, false, true),
                ),
                steer: Arc::new(NeverSteer),
                monitor_sink: Arc::new(self.clone()),
                safety_gate: None,
                output_assessor: None,
            })
        }
    }

    struct NeverSteer;
    impl SteerSignal for NeverSteer {
        fn wait<'c>(&self, _: &'c dyn Cancellation) -> BoxFuture<'c, ()> {
            Box::pin(std::future::pending())
        }
    }

    static NEXT_ARTIFACT_FIXTURE: AtomicU64 = AtomicU64::new(0);
    pub struct Artifacts {
        pub repository: Arc<ImageArtifactRepository>,
        pub database: SessionDatabase,
        pub path: PathBuf,
    }
    impl Artifacts {
        pub fn new() -> Self {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../.tmp/t62-catalog-adapter-artifacts")
                .join(format!(
                    "{}-{}",
                    std::process::id(),
                    NEXT_ARTIFACT_FIXTURE.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir_all(&path).unwrap();
            let path = std::fs::canonicalize(path).unwrap();
            let root = SelectedSessionRoot::new(path.clone(), RootOrigin::Current).unwrap();
            let database = SessionDatabase::open(root.clone()).unwrap();
            let store = ImageArtifactStore::for_session(&root, "artifacts").unwrap();
            let repository =
                Arc::new(ImageArtifactRepository::new(database.clone(), store).unwrap());
            Self {
                repository,
                database,
                path,
            }
        }
        pub async fn close(self) {
            self.database.close().await.unwrap();
        }
    }
    impl Default for Artifacts {
        fn default() -> Self {
            Self::new()
        }
    }
}
#[allow(dead_code)]
mod fixture_binding {
    use super::fixture_support::{Security as SecurityAlias, Selection as SelectionAlias};
    use std::{
        collections::BTreeMap,
        io,
        net::{IpAddr, SocketAddr},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use std::sync::atomic::AtomicU64;

    use super::fixture_support::{Artifacts, Selection, Services, Snapshot};
    use crate::composition::catalog::{self, Catalog};
    use parrot_domain::contracts::async_ops::BoxFuture;
    use parrot_domain::contracts::paths::{RootOrigin, SelectedSessionRoot};
    use parrot_domain::values::identifiers::UserSessionId;
    use parrot_foundation::{config::Configuration, template_catalog::PromptTemplateCatalog};
    use parrot_runtime::event_broker::EventBroker;
    use parrot_storage::conversation::{AgentHistoryView, ConversationRepository};
    use parrot_storage::database::SessionDatabase;
    use parrot_storage::events::EventRepository;
    use parrot_storage::history_files::{AgentHistoryFile, SessionIndex, SessionMeta};
    use parrot_tools::{
        files::{PathTipLedger, WorkspacePaths},
        web_fetch::{
            self, FetchError, Options, Request, Resolver, Response, ResponseBody, Transport,
            TransportSession, WebFetcher,
        },
    };
    use parrot_tools_process::process::ownership::owner::ShellProcessOwner;

    #[derive(Default)]
    pub struct WebState {
        pub sessions: AtomicUsize,
        pub requests: Mutex<Vec<String>>,
    }

    static CLIPBOARD_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    pub fn clipboard_history() -> AgentHistoryView {
        let sequence = CLIPBOARD_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let directory = std::env::temp_dir().join(format!(
            "host-catalog-clipboard-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(directory.join("scratch")).unwrap();
        let root = SelectedSessionRoot::new(directory.clone(), RootOrigin::Current).unwrap();
        let root_session = root.path().file_name().unwrap().to_str().unwrap();
        let launch_directory = std::env::current_dir().unwrap();
        let metadata = SessionIndex::new(
            root.clone(),
            UserSessionId::parse(root_session).unwrap(),
            launch_directory.clone(),
        )
        .unwrap();
        if metadata.find().unwrap().is_none() {
            let mut session = SessionMeta::new(
                root_session,
                launch_directory.to_str().unwrap(),
                "provider",
                "model",
            );
            session.root_agent_name = Some("main".into());
            session.mode = Some("initial".into());
            metadata.initialize(session, "fixture-root".into()).unwrap();
        }
        let repository = ConversationRepository::new(
            EventRepository::new(SessionDatabase::open(root.clone()).unwrap()),
            metadata,
        )
        .unwrap();
        let agent = format!("clipboard-{sequence}");
        repository
            .bind_agent_history(
                agent.clone(),
                Arc::new(
                    AgentHistoryFile::new(
                        root.clone(),
                        directory.join("history.jsonl"),
                        vec![agent.clone()],
                    )
                    .unwrap(),
                ),
            )
            .unwrap()
    }
    struct NetworkFixture(Arc<WebState>);
    impl Resolver for NetworkFixture {
        fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
            Box::pin(async move {
                assert_eq!(host, "catalog.invalid");
                Ok(vec!["8.8.8.8".parse().unwrap()])
            })
        }
    }
    impl Transport for NetworkFixture {
        fn session(&self) -> Result<Box<dyn TransportSession + '_>, FetchError> {
            self.0.sessions.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(NetworkFixture(self.0.clone())))
        }
    }
    impl TransportSession for NetworkFixture {
        fn send<'a>(
            &'a mut self,
            request: &'a Request,
            addresses: &'a [SocketAddr],
            _: &'a Options,
        ) -> BoxFuture<'a, Result<Response, FetchError>> {
            Box::pin(async move {
                assert_eq!(addresses, &["8.8.8.8:443".parse::<SocketAddr>().unwrap()]);
                self.0
                    .requests
                    .lock()
                    .unwrap()
                    .push(request.method.as_str().into());
                Ok(Response {
                    status_code: 200,
                    location: None,
                    content_type: Some("text/plain; charset=utf-8".into()),
                    content_encodings: vec![],
                    body: Box::new(BytesBody(b"catalog web".to_vec())),
                })
            })
        }
    }
    struct BytesBody(Vec<u8>);
    impl ResponseBody for BytesBody {
        fn read<'a>(
            &'a mut self,
            output: &'a mut [u8],
        ) -> BoxFuture<'a, Result<usize, FetchError>> {
            Box::pin(async move {
                let count = output.len().min(self.0.len());
                output[..count].copy_from_slice(&self.0[..count]);
                self.0.drain(..count);
                Ok(count)
            })
        }
    }

    pub struct Fixture {
        pub catalog: Catalog<Snapshot, Selection>,
        pub configuration: Configuration,
        pub templates: Arc<PromptTemplateCatalog>,
        pub services: Services,
        pub artifacts: Artifacts,
        pub owner: Arc<ShellProcessOwner>,
        pub web: Arc<WebState>,
    }
    impl Fixture {
        pub fn new(overrides: &str, allow_parent: bool, depth: i32) -> Self {
            let artifacts = Artifacts::new();
            let env = [
                "HOME",
                "XDG_CACHE_HOME",
                "XDG_DATA_HOME",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "WORKDIR",
            ]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    artifacts.path.join(name).to_string_lossy().into_owned(),
                )
            })
            .collect::<BTreeMap<_, _>>();
            let config_path = artifacts.path.join("config.yaml");
            std::fs::write(&config_path, overrides).unwrap();
            let (configuration, templates) = PromptTemplateCatalog::load(
                &config_path,
                &artifacts.path.join("predefined.yaml"),
                &env,
            )
            .unwrap();
            let templates = Arc::new(templates);
            let definitions = configuration.tool_definitions();
            let services = Services::default();
            let shared = Arc::new(services.clone());
            let process_services = services.process_services();
            let owner = process_services.owner.clone();
            let process = catalog::ProcessFactories::new(process_services, &definitions).unwrap();
            let agents = catalog::AgentFactories::new(
                catalog::AgentServices {
                    runtime: shared.clone(),
                    models: shared.clone(),
                    questions: shared.clone(),
                    communication: shared.clone(),
                    agent_depth: 0,
                    interactive: true,
                    templates: templates.clone(),
                    allow_parent,
                },
                &definitions,
            )
            .unwrap();
            let files = catalog::FileFactories::new(
                services.clone(),
                WorkspacePaths::default(),
                PathTipLedger::enabled(),
                artifacts.repository.clone(),
                configuration.runtime.request_limits.image_bytes_per_read,
                &definitions,
            )
            .unwrap();
            let session = catalog::SessionFactories::new(
                catalog::SessionBindings {
                    control: shared.clone(),
                    images: shared.clone(),
                    permission: shared.clone(),
                    filesystem: shared.clone(),
                    agent_depth: depth,
                    interactive: true,
                },
                &definitions,
            )
            .unwrap();
            let tasks = catalog::TaskQueueFactories::new(
                catalog::TaskQueueServices {
                    tasks: shared.clone(),
                    filesystem: shared.clone(),
                },
                &definitions,
            )
            .unwrap();
            let web = Arc::new(WebState::default());
            let network = Arc::new(NetworkFixture(web.clone()));
            let fetcher = Arc::new(WebFetcher::new(
                Arc::new(web_fetch::PublicAddressPolicy),
                network.clone(),
                network,
                Options::default(),
            ));
            let web_factory = catalog::WebFetchFactory::new(fetcher, &definitions).unwrap();
            let clipboard = catalog::ClipboardFactories::new(
                catalog::ClipboardServices {
                    history: clipboard_history(),
                    publisher: Arc::new(EventBroker::new()),
                    interactive: true,
                    agent_depth: depth,
                },
                &definitions,
            )
            .unwrap();
            let base_catalog = Catalog::new(
                process,
                agents,
                files,
                session,
                tasks,
                web_factory,
                clipboard,
            );
            let codemode_factory = crate::composition::catalog::codemode_factory(
                &definitions,
                Arc::new(parrot_codemode::CodemodeTool::<SecurityAlias>::new(
                    Arc::new(parrot_codemode::CodemodeStore::new()),
                )),
                base_catalog
                    .factories()
                    .iter()
                    .map(super::handle::<SecurityAlias>)
                    .collect(),
                |selection: &catalog::Selection<SelectionAlias>| selection.scoped.turn.clone(),
            );
            let catalog = base_catalog.with_factories(codemode_factory);
            Self {
                catalog,
                configuration,
                templates,
                services,
                artifacts,
                owner,
                web,
            }
        }
    }
}

use fixture_binding::Fixture;
use fixture_support::{NoCancel, Security, Selection as TestSelection};
use parrot_domain::{
    contracts::async_ops::{BoxFuture, Cancellation},
    values::tools::ToolCycleImageBudget,
};
use parrot_provider::{
    catalogs::Model,
    routing::{
        aliases::{ModelAliasCatalog, ModelRouter, ModelRouting},
        registry::ProviderRegistry,
    },
    sessions::{self, Provider},
};
use parrot_runtime::{agent_turn::services::TurnProfile, tool_settlement::ToolSnapshot};
use std::collections::BTreeMap;

struct PlanningProvider;
impl Provider for PlanningProvider {
    fn id(&self) -> &str {
        "fixture"
    }
    fn has_credential<'a>(
        &'a self,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<bool, sessions::Error>> {
        panic!("no credential access")
    }
    fn seed_models(&self) -> Vec<Model> {
        vec![]
    }
    fn list_models<'a>(
        &'a self,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<Vec<Model>, sessions::Error>> {
        panic!("no model discovery")
    }
    fn open_session(&self) -> Result<Arc<dyn sessions::Session>, sessions::Error> {
        panic!("no provider session")
    }
}
fn selected(id: i32) -> TurnSelection<Security> {
    let registry = Arc::new(
        ProviderRegistry::new(
            vec![Arc::new(PlanningProvider)],
            BTreeMap::from([("fixture".into(), vec![Model::new("model", "fixture")])]),
        )
        .unwrap(),
    );
    let aliases = Arc::new(ModelAliasCatalog::new(registry.clone(), vec![]).unwrap());
    let routing = Arc::new(ModelRouting::new(aliases, "fixture/model"));
    TurnSelection {
        model: ModelRouter::new(registry, routing).resolve("").unwrap(),
        profile: TurnProfile {
            id: "build".into(),
            maximum_requests: id,
            allowed_tools: None,
            disabled_tools: vec![],
        },
        security: Arc::new(Security { id: 71 }),
    }
}

#[tokio::test]
async fn all_real_catalog_handles_order_schemas_support_and_aliases_survive_materialization() {
    let fixture = Fixture::new(
        "tools:\n  read:\n    description: Configured read.\n    parameters:\n      properties:\n        path:\n          type: integer\n          minimum: 7\n",
        false,
        1,
    );
    let Fixture {
        catalog,
        configuration,
        services,
        artifacts,
        owner,
        ..
    } = fixture;
    let originals = catalog
        .factories()
        .iter()
        .map(|factory| factory.create())
        .collect::<Vec<_>>();
    let adapter = CatalogAdapter::new(catalog).unwrap();
    let first = adapter.materialize().unwrap();
    let second = adapter.materialize().unwrap();
    assert_eq!(
        first
            .tools
            .iter()
            .map(|tool| tool.definition().name.as_str())
            .collect::<Vec<_>>(),
        [
            "exec_command",
            "write_stdin",
            "interrupt_process",
            "monitor",
            "question",
            "ask",
            "reply",
            "read",
            "read_image",
            "imagegen",
            "glob",
            "write",
            "edit",
            "web_fetch",
            "agent_spawn",
            "set_agent_tasks",
            "get_agent_tasks",
            "set_checkpoint",
            "set_exit_reminder",
            "clear_exit_reminder",
            "agent_send",
            "agent_interrupt",
            "agent_status",
            "wait",
            "status",
            "compact_context",
            "request_write_permission",
            "progress",
            "clipboard_copy",
            "codemode",
        ]
    );
    assert_eq!(first.tools.len(), 30);
    assert_eq!(first.supported.iter().filter(|value| **value).count(), 28);
    for (index, (left, right)) in first.tools.iter().zip(&second.tools).enumerate() {
        match (left, right) {
            (ToolHandle::Ordinary(left), ToolHandle::Ordinary(right)) => {
                assert!(Arc::ptr_eq(left, right))
            }
            (ToolHandle::Borrowed(left), ToolHandle::Borrowed(right)) => {
                assert!(matches!(index, 24 | 25));
                assert!(Arc::ptr_eq(left, right));
            }
            _ => panic!("materialization changed handle kind"),
        }
        assert!(Arc::ptr_eq(
            &originals[index],
            &adapter.catalog.factories()[index].create()
        ));
        assert_eq!(
            first.definitions[index],
            *adapter.catalog.factories()[index].definition()
        );
    }
    assert!(matches!(first.tools[24], ToolHandle::Borrowed(_)));
    assert!(matches!(first.tools[25], ToolHandle::Borrowed(_)));
    let snapshot = ToolSnapshot::document(first).unwrap();
    assert!(snapshot.find("request_write_permission").is_none());
    assert_eq!(
        snapshot.find("bash").unwrap().definition().name,
        "exec_command"
    );
    assert!(snapshot.find("Bash").is_none());
    let definitions = snapshot.definitions();
    let read = definitions
        .iter()
        .find(|definition| definition.name == "read")
        .unwrap();
    assert_eq!(read.description, "Configured read.");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&read.parameters_json).unwrap()["properties"]["path"]
            ["minimum"],
        7
    );
    assert_eq!(
        read.parameters_json,
        configuration.runtime.tools["read"].parameters_json
    );
    assert!(
        snapshot
            .enabled_after_interruption()
            .find("agent_spawn")
            .is_none()
    );
    assert!(snapshot.enabled_after_interruption().find("wait").is_some());
    assert!(services.calls().is_empty());
    owner.dispose().await.unwrap();
    artifacts.close().await;
}

#[tokio::test]
async fn real_retained_read_receives_captured_security_and_budget_identity() {
    let fixture = Fixture::new("", true, 0);
    let Fixture {
        catalog,
        templates,
        services,
        artifacts,
        owner,
        ..
    } = fixture;
    let adapter = CatalogAdapter::new(catalog).unwrap();
    let snapshot = ToolSnapshot::document(adapter.materialize().unwrap()).unwrap();
    let selection = selected(89);
    let call = ToolInvocation::new(
        "real-read",
        r#"{"path":"file.txt"}"#,
        9_007_199_254_740_993,
        templates.clone(),
    );
    let ToolHandle::Ordinary(read) = snapshot.find("read").unwrap() else {
        panic!("read must be ordinary")
    };
    assert_eq!(read.parallel_safety(&call), ParallelSafety::ParallelSafe);
    let result = read
        .invoke(
            call,
            InvocationScope::new(
                SharedSecurity(selection.security.clone()),
                selection.clone(),
                &NoCancel,
            ),
        )
        .await
        .unwrap();
    assert_eq!(result.text, "1: alpha\n2: beta\ntotal lines in file: 2\n");
    assert_eq!(
        services
            .calls()
            .iter()
            .find(|call| call.operation == "read")
            .unwrap()
            .security_id,
        Some(71)
    );
    let ToolHandle::Ordinary(image) = snapshot.find("read_image").unwrap() else {
        panic!("image must be ordinary")
    };
    let budget = Arc::new(ToolCycleImageBudget::new(0));
    let mut call = ToolInvocation::new("image", r#"{"path":"pixel.png"}"#, 9, templates.clone());
    call.image_budget = Some(budget.clone());
    let output = image
        .invoke(
            call,
            InvocationScope::new(
                SharedSecurity(selection.security.clone()),
                selection,
                &NoCancel,
            ),
        )
        .await
        .unwrap();
    assert_eq!(output.outcome, ToolOutcome::ImageBudgetExceeded);
    assert!(budget.is_exceeded());
    assert!(output.image_artifacts.is_empty());
    owner.dispose().await.unwrap();
    artifacts.close().await;
}

#[tokio::test]
async fn retained_session_uses_immutable_turn_selection_and_boundary_sequence() {
    let fixture = Fixture::new("", true, 0);
    let Fixture {
        catalog,
        templates,
        services,
        artifacts,
        owner,
        ..
    } = fixture;
    let adapter = CatalogAdapter::new(catalog).unwrap();
    let snapshot = ToolSnapshot::document(adapter.materialize().unwrap()).unwrap();
    let selection = selected(89);
    let invoke = |name: &str, arguments: &str| {
        let ToolHandle::Ordinary(tool) = snapshot.find(name).unwrap() else {
            panic!("ordinary session tool")
        };
        tool.invoke(
            ToolInvocation::new(
                "captured",
                arguments,
                9_007_199_254_740_993,
                templates.clone(),
            ),
            InvocationScope::new(
                SharedSecurity(selection.security.clone()),
                selection.clone(),
                &NoCancel,
            ),
        )
    };
    assert!(
        invoke(
            "imagegen",
            r#"{"prompt":"A bird","output_path":"generated.png"}"#
        )
        .await
        .unwrap()
        .text
        .contains("generated.png")
    );
    let calls = services.calls();
    assert_eq!(
        calls
            .iter()
            .find(|call| call.operation == "image_generate")
            .unwrap()
            .selection_id,
        Some(89)
    );
    assert_eq!(
        invoke("set_checkpoint", r#"{"title":"boundary"}"#)
            .await
            .unwrap()
            .text,
        "boundary"
    );
    owner.dispose().await.unwrap();
    artifacts.close().await;
}

#[test]
fn output_conversion_preserves_artifacts_opaque_ids_optional_paths_and_activity() {
    use parrot_tools_process::process::ownership::inventory::{ActivityKind, YieldedShellProcess};
    let artifact = parrot_storage::artifacts::ImageArtifactMetadata {
        artifact_id: "artifact".into(),
        sha256: "sha".into(),
        media_type: "image/png".into(),
        byte_length: 9_007_199_254_740_993,
        width: 1,
        height: 2,
        frame_count: 3,
        aggregate_pixels: 6,
        display_name: "name".into(),
        origin: "origin".into(),
    };
    for kind in [ActivityKind::Execution, ActivityKind::Monitor] {
        let output = output_to_runtime(catalog::Output {
            text: "body".into(),
            image_artifacts: vec![artifact.clone()],
            steers: vec!["command advisory".into()],
            outcome: files::FileToolOutcome::ImageBudgetExceeded,
            yielded_process: Some(YieldedShellProcess {
                process_id: "00001-opaque".into(),
                name: "work".into(),
                inventory_instance_id: "inventory".into(),
                visible_revision: u64::MAX,
                stdout_path: Some("".into()),
                stderr_path: None,
                activity_kind: kind,
            }),
            display_result: None,
            presentation: parrot_domain::contracts::tools::ToolOutputPresentation::Bounded,
        });
        assert_eq!(output.text, "body");
        assert_eq!(output.steers, ["command advisory"]);
        assert_eq!(output.image_artifacts, vec![artifact.clone()]);
        assert_eq!(output.outcome, ToolOutcome::ImageBudgetExceeded);
        let yielded = output.yielded_process.unwrap();
        assert_eq!(yielded.process_id, "00001-opaque");
        assert_eq!(yielded.name, "work");
        assert_eq!(yielded.inventory_instance_id, "inventory");
        assert_eq!(yielded.visible_revision, u64::MAX);
        assert_eq!(yielded.stdout_path, Some("".into()));
        assert_eq!(yielded.stderr_path, None);
        assert_eq!(
            yielded.activity_kind.value(),
            if kind == ActivityKind::Execution {
                0
            } else {
                1
            }
        );
    }
}

#[tokio::test]
async fn invocation_conversion_preserves_templates_call_boundary_and_shared_image_budget() {
    let fixture = Fixture::new("", true, 0);
    let mut call =
        ToolInvocation::new("call", "raw arguments", i64::MAX, fixture.templates.clone());
    let budget = Arc::new(ToolCycleImageBudget::new(10));
    call.image_budget = Some(budget.clone());
    let converted = invocation_to_catalog(call);
    assert_eq!(converted.call_id, "call");
    assert_eq!(converted.arguments_json, "raw arguments");
    assert_eq!(converted.assistant_sequence, i64::MAX);
    assert!(Arc::ptr_eq(&converted.prompt_templates, &fixture.templates));
    assert!(Arc::ptr_eq(
        &converted.image_budget.as_ref().unwrap().budget,
        &budget
    ));
    assert!(budget.try_accept(11).is_ok_and(|accepted| !accepted));
    assert!(converted.image_budget.unwrap().budget.is_exceeded());
    fixture.owner.dispose().await.unwrap();
    drop(fixture.catalog);
    fixture.artifacts.close().await;
}

#[test]
fn typed_errors_preserve_messages_and_diagnostic_failure_family() {
    use parrot_tools::{
        session::{Failure, FailureKind as SessionFailureKind},
        tasks_queues::{FailureKind as QueueFailureKind, ToolFailure as QueueFailure},
    };
    let cases = vec![
        (
            catalog::Error::Process(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            )),
            FailureKind::AccessDenied,
        ),
        (
            catalog::Error::File(files::FileToolError::GlobTimeout),
            FailureKind::Timeout,
        ),
        (
            catalog::Error::Session(Failure::new(SessionFailureKind::InvalidOperation, "closed")),
            FailureKind::InvalidOperation,
        ),
        (
            catalog::Error::TaskQueue(QueueFailure::new(QueueFailureKind::Argument, "invalid")),
            FailureKind::Argument,
        ),
        (
            catalog::Error::WebFetch(parrot_tools::web_fetch::FetchError::Io(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"),
            )),
            FailureKind::Timeout,
        ),
    ];
    for (error, kind) in cases {
        let message = error.to_string();
        let converted = error_to_runtime(error);
        assert_eq!(converted.message, message);
        assert_eq!(converted.kind, kind);
    }
}

struct Cancelled;
impl Cancellation for Cancelled {
    fn is_cancelled(&self) -> bool {
        true
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
#[tokio::test]
async fn retained_operation_cancellation_is_not_rendered_as_success() {
    let Fixture {
        catalog,
        templates,
        services,
        artifacts,
        owner,
        ..
    } = Fixture::new("", true, 0);
    let adapter = CatalogAdapter::new(catalog).unwrap();
    let snapshot = ToolSnapshot::document(adapter.materialize().unwrap()).unwrap();
    let ToolHandle::Ordinary(read) = snapshot.find("read").unwrap() else {
        panic!("read must be ordinary")
    };
    let selection = selected(89);
    let result = read
        .invoke(
            ToolInvocation::new("cancel", r#"{"path":"file.txt"}"#, 9, templates.clone()),
            InvocationScope::new(
                SharedSecurity(selection.security.clone()),
                selection,
                &Cancelled,
            ),
        )
        .await;
    assert!(matches!(result, Err(OperationError::Cancelled)));
    assert!(services.calls().is_empty());
    owner.dispose().await.unwrap();
    artifacts.close().await;
}

#[test]
fn codemode_registers_with_the_config_key_and_hides_without_it() {
    let with_key = BTreeMap::from([(
        "codemode".to_owned(),
        parrot_domain::values::tools::ConfiguredToolDefinition::new(
            "Run JavaScript that calls other tools.",
            r#"{"type":"object","properties":{"code":{"type":"string"}},"required":["code"]}"#,
        ),
    )]);
    let definitions = crate::composition::catalog::definitions_from(with_key);
    let tool: Arc<parrot_codemode::CodemodeTool<Security>> = Arc::new(
        parrot_codemode::CodemodeTool::new(Arc::new(parrot_codemode::CodemodeStore::new())),
    );
    assert!(
        crate::composition::catalog::codemode_factory::<Security, fixture_support::Selection>(
            &definitions,
            tool.clone(),
            Vec::new(),
            |selection: &catalog::Selection<TestSelection>| selection.scoped.turn.clone(),
        )
        .is_some(),
        "the factory registers when the config declares codemode"
    );

    let definitions = crate::composition::catalog::definitions_from(BTreeMap::new());
    assert!(
        crate::composition::catalog::codemode_factory::<Security, fixture_support::Selection>(
            &definitions,
            tool,
            Vec::new(),
            |selection: &catalog::Selection<TestSelection>| selection.scoped.turn.clone(),
        )
        .is_none(),
        "the factory hides codemode when the config omits it"
    );
}

#[tokio::test]
async fn codemode_runner_receives_siblings_but_not_codemode() {
    let fixture = Fixture::new(
        "tools:\n  read:\n    description: Configured read.\n    parameters:\n      properties:\n        path:\n          type: integer\n          minimum: 7\n  codemode:\n    description: Run JavaScript that calls other tools.\n    parameters:\n      type: object\n      properties:\n        code:\n          type: string\n      required:\n      - code\n",
        false,
        1,
    );
    // The assembled definition embeds the sibling declarations, not
    // codemode's own. Read it before the adapter consumes the catalog.
    let codemode_definition = fixture
        .catalog
        .factories()
        .iter()
        .find(|factory| factory.name() == "codemode")
        .expect("the factory registers")
        .definition()
        .clone();
    let adapter = CatalogAdapter::new(fixture.catalog).unwrap();
    let inventory = adapter.materialize().unwrap();
    let names: Vec<String> = inventory
        .tools
        .iter()
        .map(|tool| tool.definition().name.clone())
        .collect();
    // The runner is built from the base catalog's factories, which precede
    // the codemode factory: every sibling, never codemode itself.
    assert!(names.contains(&"codemode".to_string()), "{names:?}");
    assert!(
        names.iter().filter(|name| *name == "codemode").count() == 1,
        "exactly one codemode entry: {names:?}"
    );
    assert!(
        codemode_definition.description.contains("### `read`"),
        "{}",
        codemode_definition.description
    );
    assert!(
        !codemode_definition.description.contains("### `codemode`"),
        "codemode must not declare itself: {}",
        codemode_definition.description
    );
}
