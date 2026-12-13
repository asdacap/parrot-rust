//! Source operands: ExecCommandToolTests, MonitorToolTests, and
//! ShellProcessInteractionTests. The pass-through launcher below owns real OS
//! processes but provides no sandbox, filesystem authorization, or T36 approval.

use parrot_tools_process::process::execution::MAX_OUTPUT_CHARACTERS;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use parrot_domain::contracts::async_ops::{BoxFuture, Cancellation, OperationError};
use parrot_domain::contracts::paths::ResolvedRead;
use parrot_domain::contracts::safety::{CommandSafetyGate, SafetyGateRefusal};
use parrot_domain::contracts::security::{AccessSnapshot, InvocationScope};
use parrot_domain::contracts::tools::{ParallelSafety, Tool};
use parrot_domain::protocol::messages::parrot::{Delivery, InputSource};
use parrot_domain::values::tools::{ConfiguredToolDefinition, ToolDefinitionCatalog};
use parrot_foundation::template_catalog::PromptTemplateCatalog;
use parrot_storage::artifacts::output_blobs::spill_limit_text;
use parrot_tools_process::process::execution::{LaunchSpec, ShellProcessExecution, TerminalMode};
use parrot_tools_process::process::ownership::domain::CapturedProcessLauncher;
use parrot_tools_process::process::ownership::execution::{
    Execution, NeverCancelled, ProcessLifetime,
};
use parrot_tools_process::process::ownership::inventory::ActivityKind;
use parrot_tools_process::process::ownership::managed::{
    CompletionMessage, CompletionSink, ProcessDiagnostic, ProcessDiagnostics,
};
use parrot_tools_process::process::ownership::monitor::{
    MonitorDelivery, MonitorEvent, MonitorIdentity, MonitorInputSource, MonitorReport, MonitorSink,
};
use parrot_tools_process::process::ownership::owner::{ProcessAgent, ShellProcessOwner};
use parrot_tools_process::process::tools::{
    CommandRequest, ExecCommandPolicy, ProcessInvocation, ProcessResolver, ProcessTool,
    ProcessToolFactory, ProcessToolKind, ProcessToolResult, ProcessToolServices, ProcessWorkspace,
    ResolvedProcess, SteerSignal,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

const LIMIT: Duration = Duration::from_secs(20);
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct NoProcessDiagnostics;
impl ProcessDiagnostics for NoProcessDiagnostics {
    fn write(&self, _: ProcessDiagnostic) {}
}

struct NeverSteer;
impl SteerSignal for NeverSteer {
    fn wait<'c>(&self, _: &'c dyn Cancellation) -> BoxFuture<'c, ()> {
        Box::pin(std::future::pending())
    }
}

struct ManualSteer {
    fired: Arc<Notify>,
}
impl SteerSignal for ManualSteer {
    fn wait<'c>(&self, _: &'c dyn Cancellation) -> BoxFuture<'c, ()> {
        let fired = Arc::clone(&self.fired);
        Box::pin(async move { fired.notified().await })
    }
}

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!(
                "t57-wrapper-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct CapturedSecurity(Arc<u64>);
impl AccessSnapshot for CapturedSecurity {
    type Error = io::Error;

    fn check_read(&self, _: &ResolvedRead) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "fixture capture denies filesystem access",
        ))
    }

    fn check_write(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "fixture capture denies filesystem access",
        ))
    }
}

struct LaunchRecord {
    request: CommandRequest,
    marker: Arc<u64>,
}

/// Explicit synthetic launch planning, not production sandbox composition.
struct PassThroughLauncher {
    shell: PathBuf,
    workspace: PathBuf,
    blobs: PathBuf,
    environment: BTreeMap<String, String>,
    spill_limit: usize,
    records: Mutex<Vec<LaunchRecord>>,
    executions: Mutex<Vec<Arc<ShellProcessExecution>>>,
    failure: Mutex<Option<(io::ErrorKind, String)>>,
}
impl CapturedProcessLauncher for PassThroughLauncher {
    type Request = CommandRequest;
    type Security = CapturedSecurity;

    fn launch(
        &self,
        request: CommandRequest,
        security: CapturedSecurity,
        lifetime: Arc<ProcessLifetime>,
    ) -> BoxFuture<'_, io::Result<Arc<dyn Execution>>> {
        Box::pin(async move {
            let mut spec = LaunchSpec::new(&self.shell);
            spec.args = vec![
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                request.command.clone().into(),
            ];
            spec.current_dir = Some(self.workspace.clone());
            spec.environment.extend(
                self.environment
                    .iter()
                    .map(|(key, value)| (key.into(), Some(value.into()))),
            );
            spec.environment.extend(
                request
                    .environment
                    .iter()
                    .map(|(key, value)| (key.into(), Some(value.into()))),
            );
            self.records.lock().unwrap().push(LaunchRecord {
                request: request.clone(),
                marker: security.0,
            });
            if let Some((kind, message)) = self.failure.lock().unwrap().clone() {
                return Err(io::Error::new(kind, message));
            }
            let mut execution = match request.terminal_mode {
                TerminalMode::Pipe => {
                    ShellProcessExecution::start_pipe(&spec, &self.blobs, self.spill_limit)?
                }
                TerminalMode::PseudoTerminal => {
                    let helper = std::env::var_os("T57_PTY_HELPER")
                        .or_else(|| option_env!("PARROT_PTY_HELPER").map(Into::into))
                        .expect("PTY wrapper tests require the retained built helper; no pipe fallback is permitted");
                    ShellProcessExecution::start_pty(
                        &spec,
                        Path::new(&helper),
                        &self.blobs,
                        24,
                        80,
                        self.spill_limit,
                    )
                    .await?
                }
            };
            execution.bind_cancellation(lifetime)?;
            let execution = Arc::new(execution);
            self.executions.lock().unwrap().push(Arc::clone(&execution));
            Ok(execution as Arc<dyn Execution>)
        })
    }
}

struct Workspace(String);
impl ProcessWorkspace for Workspace {
    fn root(&self) -> &str {
        &self.0
    }

    // This metadata query is deliberately not a security check.
    fn resolves_to_root(&self, target: &str) -> bool {
        fs::canonicalize(target).is_ok_and(|actual| actual == Path::new(&self.0))
    }
}

#[derive(Default)]
struct Resolver {
    routes: Mutex<BTreeMap<String, (Arc<ShellProcessOwner>, String)>>,
    calls: Mutex<Vec<String>>,
}
impl Resolver {
    fn route(&self, address: &str, owner: &Arc<ShellProcessOwner>, name: &str) {
        self.routes
            .lock()
            .unwrap()
            .insert(address.into(), (Arc::clone(owner), name.into()));
    }
}
impl ProcessResolver for Resolver {
    fn resolve(&self, address: &str) -> io::Result<ResolvedProcess> {
        self.calls.lock().unwrap().push(address.into());
        self.routes
            .lock()
            .unwrap()
            .get(address)
            .map(|(owner, name)| ResolvedProcess {
                owner: Arc::clone(owner),
                name: name.clone(),
            })
            .ok_or_else(|| io::Error::other("resource owner unavailable"))
    }
}

#[derive(Clone, Debug)]
enum Row {
    Event(MonitorEvent),
    Completion(CompletionMessage),
}
struct RecordingSink {
    templates: Arc<PromptTemplateCatalog>,
    rows: Mutex<Vec<Row>>,
    failures: Mutex<Vec<String>>,
}
impl RecordingSink {
    fn render(&self, key: &str, arguments: &[(&str, String)]) -> io::Result<String> {
        let arguments = arguments
            .iter()
            .map(|(key, value)| ((*key).into(), Value::String(value.clone())))
            .collect::<Vec<_>>();
        self.templates
            .render(key, &arguments, &NeverCancelled)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    async fn rows(&self, count: usize) -> Vec<Row> {
        tokio::time::timeout(LIMIT, async {
            loop {
                let rows = self.rows.lock().unwrap().clone();
                if rows.len() >= count {
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real owner did not deliver expected rows")
    }
}
impl CompletionSink for RecordingSink {
    fn send<'a>(
        &'a self,
        message: &'a CompletionMessage,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            cancellation
                .check()
                .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
            self.rows
                .lock()
                .unwrap()
                .push(Row::Completion(message.clone()));
            Ok(())
        })
    }
}
impl MonitorSink for RecordingSink {
    fn render_event(&self, identity: &MonitorIdentity, lines: &str) -> io::Result<String> {
        self.render(
            "monitor.event",
            &[
                ("name", identity.name.clone()),
                ("description", identity.description.clone()),
                ("lines", lines.into()),
            ],
        )
    }

    fn persist_event<'a>(
        &'a self,
        _: String,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<String>> {
        // All source rows below are inline; do not pretend to persist a large event.
        Box::pin(async {
            Err(io::Error::other(
                "unexpected oversized monitor event in inline-row fixture",
            ))
        })
    }

    fn send_event<'a>(
        &'a self,
        event: MonitorEvent,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            cancellation
                .check()
                .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
            self.rows.lock().unwrap().push(Row::Event(event));
            Ok(())
        })
    }

    fn observe_failed(&self, _: &MonitorIdentity, failure: &io::Error) {
        self.failures.lock().unwrap().push(failure.to_string());
    }

    fn render_completion(
        &self,
        identity: &MonitorIdentity,
        report: &MonitorReport,
    ) -> io::Result<String> {
        self.render(
            "monitor.ended",
            &[
                ("name", identity.name.clone()),
                ("description", identity.description.clone()),
                ("events", report.events.to_string()),
                ("reason", report.reason.as_str().into()),
                ("exit_code", report.exit_code.clone()),
                ("error", report.error.clone()),
                ("timeout_ms", report.timeout_ms.clone()),
            ],
        )
    }
}

struct Fixture {
    directory: Directory,
    owner: Arc<ShellProcessOwner>,
    launcher: Arc<PassThroughLauncher>,
    resolver: Arc<Resolver>,
    sink: Arc<RecordingSink>,
    definitions: ToolDefinitionCatalog,
    services: Arc<ProcessToolServices<PassThroughLauncher>>,
    security: CapturedSecurity,
    templates: Arc<PromptTemplateCatalog>,
}
impl Fixture {
    fn new() -> Self {
        Self::with_configuration("")
    }

    fn with_configuration(content: &str) -> Self {
        Self::with_configuration_and_steer(content, Arc::new(NeverSteer))
    }

    fn with_configuration_and_steer(content: &str, steer: Arc<dyn SteerSignal>) -> Self {
        Self::build(content, MAX_OUTPUT_CHARACTERS, steer)
    }

    fn with_configuration_and_spill_limit(content: &str, spill_limit: usize) -> Self {
        Self::build(content, spill_limit, Arc::new(NeverSteer))
    }

    fn build(content: &str, spill_limit: usize, steer: Arc<dyn SteerSignal>) -> Self {
        let directory = Directory::new();
        let environment =
            BTreeMap::from([("HOME".into(), directory.0.to_string_lossy().into_owned())]);
        let (configuration, templates) =
            PromptTemplateCatalog::from_content(content, &environment).unwrap();
        let definitions = ToolDefinitionCatalog::new(
            &configuration
                .runtime
                .tools
                .iter()
                .map(|(name, definition)| {
                    (
                        name.clone(),
                        ConfiguredToolDefinition::new(
                            &definition.description,
                            &definition.parameters_json,
                        ),
                    )
                })
                .collect(),
        );
        let templates = Arc::new(templates);
        let fixture_templates = Arc::clone(&templates);
        let sink = Arc::new(RecordingSink {
            templates: Arc::clone(&templates),
            rows: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
        });
        let owner_id = format!(
            "t57-owner-{}",
            directory.0.file_name().unwrap().to_string_lossy()
        );
        let owner = Arc::new(
            ShellProcessOwner::new(
                owner_id.clone(),
                None,
                sink.clone(),
                Arc::new(NoProcessDiagnostics),
            )
            .unwrap(),
        );
        let resolver = Arc::new(Resolver::default());
        let environment = BTreeMap::from([
            ("WORKDIR".into(), directory.0.to_string_lossy().into_owned()),
            (
                "SCRATCH_DIR".into(),
                directory
                    .0
                    .join("shared scratch")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "AGENT_SCRATCH_DIR".into(),
                directory
                    .0
                    .join("agent scratch")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "AGENT_DIR".into(),
                directory.0.join("history").to_string_lossy().into_owned(),
            ),
        ]);
        for path in environment.values() {
            fs::create_dir_all(path).unwrap();
        }
        let blobs = directory.0.join("blobs");
        fs::create_dir(&blobs).unwrap();
        let launcher = Arc::new(PassThroughLauncher {
            shell: std::env::var_os("T57_TEST_SHELL")
                .expect("set T57_TEST_SHELL to the explicit retained Nix bash")
                .into(),
            workspace: directory.0.clone(),
            blobs,
            environment,
            spill_limit,
            records: Mutex::new(Vec::new()),
            executions: Mutex::new(Vec::new()),
            failure: Mutex::new(None),
        });
        let services = Arc::new(ProcessToolServices {
            owner: Arc::clone(&owner),
            agent: ProcessAgent {
                session_id: owner_id,
                name: "wrapper-fixture".into(),
                parent_session_id: "parent-session".into(),
                parent_name: "parent".into(),
                depth: 1,
            },
            launcher: Arc::clone(&launcher),
            resolver: resolver.clone(),
            workspace: Arc::new(Workspace(directory.0.to_string_lossy().into_owned())),
            read_only_prefixes: configuration
                .runtime
                .read_only_exec_command_prefixes
                .as_slice()
                .to_vec(),
            exec_command_yield_after: Duration::from_millis(
                configuration.runtime.exec_command_yield_after_ms as u64,
            ),
            exec_command_policy: Arc::new(ExecCommandPolicy::new(
                configuration.runtime.exec_command_reject_sleep,
                configuration.runtime.exec_command_strip_leading_sleep,
                configuration
                    .runtime
                    .exec_command_summarize_stderr_on_success,
            )),
            steer: Arc::clone(&steer),
            monitor_sink: sink.clone(),
            safety_gate: None,
            output_assessor: None,
        });
        Self {
            directory,
            owner,
            launcher,
            resolver,
            sink,
            definitions,
            services,
            security: CapturedSecurity(Arc::new(73)),
            templates: fixture_templates,
        }
    }

    fn tool(&self, kind: ProcessToolKind) -> ProcessTool<PassThroughLauncher> {
        ProcessToolFactory::new(kind, Arc::clone(&self.services), &self.definitions)
            .unwrap()
            .create()
    }

    async fn invoke(&self, kind: ProcessToolKind, arguments: Value) -> ProcessToolResult {
        self.invoke_json(kind, &arguments.to_string()).await
    }

    async fn invoke_json(&self, kind: ProcessToolKind, arguments: &str) -> ProcessToolResult {
        tokio::time::timeout(
            LIMIT,
            self.tool(kind).invoke(
                ProcessInvocation::new("wrapper-call", arguments, self.templates.clone()),
                InvocationScope::new(self.security.clone(), (), &NeverCancelled),
            ),
        )
        .await
        .expect("wrapper invocation timed out")
        .unwrap()
    }

    async fn exec(&self, arguments: Value) -> ProcessToolResult {
        self.invoke(ProcessToolKind::ExecCommand, arguments).await
    }

    async fn finish(&self) {
        tokio::time::timeout(LIMIT, self.owner.dispose())
            .await
            .expect("owner disposal timed out")
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // Also terminate the fixture's OS processes on an assertion/timeout failure.
        for execution in self.launcher.executions.lock().unwrap().iter() {
            execution.request_cancel();
        }
    }
}

fn completed(text: &str, exit: i32, suffix: &str) {
    assert!(
        text.starts_with(&format!("Process exited with code {exit} after ")),
        "{text}"
    );
    assert!(text.ends_with(suffix), "{text}");
}

async fn live_text(path: &Path, expected: &str) {
    tokio::time::timeout(LIMIT, async {
        loop {
            if fs::read_to_string(path).is_ok_and(|actual| actual == expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native live output did not arrive");
}

#[tokio::test]
async fn factory_uses_actual_configured_definitions_names_aliases_and_schemas() {
    let fixture = Fixture::new();
    for (kind, name) in [
        (ProcessToolKind::ExecCommand, "exec_command"),
        (ProcessToolKind::WriteStdin, "write_stdin"),
        (ProcessToolKind::InterruptProcess, "interrupt_process"),
        (ProcessToolKind::Monitor, "monitor"),
    ] {
        let definition = ConfiguredToolDefinition::new(
            format!("Custom {name} description"),
            json!({
                "type": "object",
                "properties": {
                    "metadata": {
                        "type": "object",
                        "properties": {
                            "kind": {"enum": [name]},
                            "labels": {"type": "array", "items": {"type": "string"}}
                        }
                    }
                }
            })
            .to_string(),
        );
        let definitions =
            ToolDefinitionCatalog::new(&BTreeMap::from([(name.into(), definition.clone())]));
        let factory =
            ProcessToolFactory::new(kind, Arc::clone(&fixture.services), &definitions).unwrap();
        let tool = factory.create();
        assert_eq!(factory.definition(), &definition);
        assert_eq!(tool.definition(), &definition);
        assert_eq!(kind.name(), name);
        assert_eq!(
            kind.aliases(),
            if kind == ProcessToolKind::ExecCommand {
                &["bash"][..]
            } else {
                &[]
            }
        );
        assert_eq!(
            tool.enabled_after_interruption(),
            kind == ProcessToolKind::InterruptProcess
        );
    }
    fixture.finish().await;
}

#[tokio::test]
async fn exec_default_waits_for_completion_beyond_one_second() {
    let fixture = Fixture::new();
    let result = fixture
        .exec(json!({"command":"printf started; sleep 1.2; printf done"}))
        .await;
    assert!(result.yielded_process.is_none());
    completed(&result.text, 0, "s\n[stdout]\nstarteddone");
    fixture.finish().await;
}

#[tokio::test]
async fn exec_yields_after_a_ten_second_configured_wait() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 10000\n");
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        fixture.exec(json!({
            "command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done"
        })),
    )
    .await
    .expect("exec did not automatically yield");
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(result.yielded_process.is_some());
    fixture.finish().await;
}

#[tokio::test]
async fn exec_run_async_false_uses_the_configured_wait() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 150\n");
    let completed_result = fixture
        .exec(json!({"command":"printf done","run_async":false}))
        .await;
    assert!(completed_result.yielded_process.is_none());
    completed(&completed_result.text, 0, "s\n[stdout]\ndone");

    for run_async in [None, Some(false)] {
        let mut arguments = json!({
            "command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; printf done"
        });
        if let Some(value) = run_async {
            arguments["run_async"] = json!(value);
        }
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(2), fixture.exec(arguments))
            .await
            .expect("exec ignored the configured automatic yield time");
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(result.yielded_process.is_some());
    }
    fixture.finish().await;
}

#[tokio::test]
async fn exec_timeout_overrides_the_configured_wait_without_stopping_the_process() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 10000\n");
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.exec(json!({
            "command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; printf done",
            "timeout_ms":150,
            "run_async":false
        })),
    )
    .await
    .expect("exec ignored the explicit timeout");
    assert!(started.elapsed() >= Duration::from_millis(150));
    let name = result.yielded_process.expect("exec did not yield").name;
    fs::write(fixture.directory.0.join("release"), "").unwrap();
    let claim = fixture.owner.claim(&name).await.unwrap();
    let complete = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!complete.running);
    completed(
        &complete.format(&fixture.templates).unwrap(),
        0,
        "s\n[stdout]\ndone",
    );
    fixture.finish().await;
}

#[tokio::test]
async fn exec_run_async_takes_precedence_over_timeout() {
    let fixture = Fixture::new();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.exec(json!({
            "command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done",
            "timeout_ms":10000,
            "run_async":true
        })),
    )
    .await
    .expect("exec waited despite run_async");
    assert!(result.yielded_process.is_some());
    fixture.finish().await;
}

#[tokio::test]
async fn exec_run_async_false_yields_as_soon_as_a_steer_arrives() {
    let fired = Arc::new(Notify::new());
    let fixture = Fixture::with_configuration_and_steer(
        "exec_command_yield_after_ms: 10000\n",
        Arc::new(ManualSteer {
            fired: Arc::clone(&fired),
        }),
    );
    let trigger = Arc::clone(&fired);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.notify_one();
    });
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.exec(json!({
            "command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.05; done"
        })),
    )
    .await
    .expect("exec did not yield on steer");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(result.yielded_process.is_some());
    let name = result.yielded_process.unwrap().name;

    fs::write(fixture.directory.0.join("release"), "").unwrap();
    let claim = fixture.owner.claim(&name).await.unwrap();
    let complete = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!complete.running);
    completed(&complete.format(&fixture.templates).unwrap(), 0, "s");
    assert!(fixture.owner.observe_active().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn real_completion_environment_and_owned_security_capture_reach_the_launcher() {
    let fixture = Fixture::with_configuration_and_spill_limit("", 2 * 1024);
    let result = fixture
        .exec(json!({"command":"printf out; printf err >&2; exit 7"}))
        .await;
    completed(&result.text, 7, "s\n[stdout]\nout\n[stderr]\nerr");
    assert!(result.yielded_process.is_none());
    assert!(fixture.owner.observe_active().is_empty());
    assert!(fixture.sink.rows.lock().unwrap().is_empty());

    for (environment, expected) in [
        (json!({"COMMAND_VALUE":"available"}), "<available>"),
        (json!({"COMMAND_VALUE":""}), "<>"),
        (
            json!({"COMMAND_VALUE":"$(printf injected); * ' quoted"}),
            "<$(printf injected); * ' quoted>",
        ),
    ] {
        let result = fixture
            .exec(json!({"command":"printf '<%s>' \"$COMMAND_VALUE\"", "env":environment}))
            .await;
        completed(&result.text, 0, &format!("s\n[stdout]\n{expected}"));
    }
    let inherited = fixture
        .exec(json!({"command":"printf '%s' \"$PATH\""}))
        .await;
    // The inherited PATH exceeds the 2 KiB inline limit in this environment,
    // so the launcher capture is verified in the spill blob instead.
    assert!(
        inherited
            .text
            .starts_with("Process exited with code 0 after ")
    );
    let notice = "\nTool output exceeded 2 KiB and was saved to ";
    let (_, path) = inherited
        .text
        .split_once(notice)
        .expect("inherited PATH output spills");
    let path = path.lines().next().unwrap().strip_suffix('.').unwrap();
    let durable = fs::read_to_string(Path::new(path)).unwrap();
    assert!(durable.ends_with(&format!("\n[stdout]\n{}", std::env::var("PATH").unwrap())));
    let command =
        "printf '<%s>' \"$WORKDIR\" \"${SCRATCH_DIR}\" \"$AGENT_SCRATCH_DIR\" \"${AGENT_DIR}\"";
    let expected = ["WORKDIR", "SCRATCH_DIR", "AGENT_SCRATCH_DIR", "AGENT_DIR"]
        .map(|key| format!("<{}>", fixture.launcher.environment[key]))
        .concat();
    let original = fixture.exec(json!({"command":command})).await;
    completed(&original.text, 0, &format!("s\n[stdout]\n{expected}"));
    let empty = fixture.exec(json!({"command":command,"env":{"WORKDIR":"","SCRATCH_DIR":"","AGENT_SCRATCH_DIR":"","AGENT_DIR":""}})).await;
    completed(&empty.text, 0, "s\n[stdout]\n<><><><>");
    let literal = fixture.exec(json!({"command":command,"env":{"WORKDIR":"$SCRATCH_DIR","SCRATCH_DIR":"${WORKDIR}/literal path","AGENT_SCRATCH_DIR":"$(printf injected); * ' quoted","AGENT_DIR":"`printf injected`"}})).await;
    completed(
        &literal.text,
        0,
        "s\n[stdout]\n<$SCRATCH_DIR><${WORKDIR}/literal path><$(printf injected); * ' quoted><`printf injected`>",
    );
    let reset = fixture.exec(json!({"command":command})).await;
    completed(&reset.text, 0, &format!("s\n[stdout]\n{expected}"));
    {
        let records = fixture.launcher.records.lock().unwrap();
        assert!(
            records
                .iter()
                .all(|record| Arc::ptr_eq(&record.marker, &fixture.security.0))
        );
        assert_eq!(*records[0].marker, 73);
        assert_eq!(
            records[0].request.command,
            "printf out; printf err >&2; exit 7"
        );
        assert_eq!(records[0].request.terminal_mode, TerminalMode::Pipe);
        assert_eq!(
            records[1].request.environment,
            vec![("COMMAND_VALUE".into(), "available".into())]
        );
    }
    fixture.finish().await;
}

#[tokio::test]
async fn exec_stderr_summary_counts_inline_lines_without_changing_capture() {
    let stdout = "answer\n[stderr]\nstdout stays";
    for (fixture, summarized) in [
        (Fixture::new(), true),
        (
            Fixture::with_configuration("exec_command_summarize_stderr_on_success: false\n"),
            false,
        ),
    ] {
        for (stderr, lines) in [
            ("warning one\nwarning two\n", 2),
            ("warning one\nwarning two", 2),
            ("warning one\r\nwarning two\r\n", 2),
            ("warning one\n\nwarning two\n", 3),
            ("unterminated warning", 1),
            ("\n", 1),
        ] {
            let result = fixture
                .exec(json!({
                    "command":"printf '%s' \"$OUT\"; printf '%s' \"$ERR\" >&2",
                    "env":{"OUT":stdout,"ERR":stderr}
                }))
                .await;
            let execution = fixture
                .launcher
                .executions
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .clone();
            let raw = execution.wait().await.unwrap();
            assert_eq!(raw.stdout, stdout);
            assert_eq!(raw.stderr, stderr);
            assert_eq!(
                fs::read_to_string(execution.stderr_path().unwrap()).unwrap(),
                stderr
            );
            let shown_stderr = if summarized {
                format!("<{lines} lines omitted to save context>")
            } else {
                stderr.to_owned()
            };
            completed(
                &result.text,
                0,
                &format!("s\n[stdout]\n{stdout}\n[stderr]\n{shown_stderr}"),
            );
            if summarized && !stderr.trim().is_empty() {
                assert!(!result.text.contains(stderr), "{}", result.text);
            }
        }
        fixture.finish().await;
    }
}

#[tokio::test]
async fn exec_stderr_summary_preserves_empty_and_nonzero_stderr() {
    let fixture = Fixture::new();
    let empty = fixture.exec(json!({"command":"printf answer"})).await;
    completed(&empty.text, 0, "s\n[stdout]\nanswer");
    assert!(!empty.text.contains("[stderr]"));
    let failed = fixture
        .exec(json!({"command":"printf answer; printf 'warning one\\nwarning two\\n' >&2; exit 7"}))
        .await;
    completed(
        &failed.text,
        7,
        "s\n[stdout]\nanswer\n[stderr]\nwarning one\nwarning two\n",
    );
    assert!(!failed.text.contains("truncated"));
    fixture.finish().await;
}

#[tokio::test]
async fn exec_stderr_summary_yielded_completion_preserves_live_stderr() {
    for exit in [7, 0] {
        let fixture = Fixture::new();
        let stderr = "warning one\nwarning two\n";
        let initial = fixture
            .exec(json!({
                "command":"printf answer; printf '%s' \"$ERR\" >&2; while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; exit \"$STATUS\"",
                "name":"summary-background",
                "run_async":true,
                "env":{"ERR":stderr,"STATUS":exit.to_string()}
            }))
            .await;
        let yielded = initial.yielded_process.unwrap();
        let stderr_path = yielded.stderr_path.unwrap();
        live_text(&stderr_path, stderr).await;
        fs::write(fixture.directory.0.join("release"), "").unwrap();
        let rows = fixture.sink.rows(1).await;
        let Row::Completion(message) = &rows[0] else {
            panic!("exec completion was emitted as monitor event")
        };
        let execution = fixture
            .launcher
            .executions
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        let raw = execution.wait().await.unwrap();
        assert_eq!(raw.stdout, "answer");
        assert_eq!(raw.stderr, stderr);
        assert_eq!(raw.exit_code, exit);
        assert_eq!(fs::read_to_string(&stderr_path).unwrap(), stderr);
        let output = message
            .text
            .strip_prefix("Shell process 'summary-background' completed.\n")
            .unwrap();
        if exit == 0 {
            completed(
                output,
                0,
                "s\n[stdout]\nanswer\n[stderr]\n<2 lines omitted to save context>",
            );
            assert!(!message.text.contains(stderr), "{}", message.text);
        } else {
            completed(
                output,
                exit,
                &format!("s\n[stdout]\nanswer\n[stderr]\n{stderr}"),
            );
            assert!(!message.text.contains("truncated"));
        }
        fixture.finish().await;
    }
}

#[tokio::test]
async fn exec_stderr_summary_uses_invocation_templates_after_yielding() {
    for yielded in [false, true] {
        let fixture = Fixture::new();
        let (_, templates) = PromptTemplateCatalog::from_content(
            "prompt_templates:\n  exec-command.stderr-summary:\n    template: 'custom-summary<{line_count}>'\n    allowed_arguments: [line_count]\n    required_arguments: [line_count]\n",
            &BTreeMap::from([("HOME".into(), fixture.directory.0.to_string_lossy().into_owned())]),
        )
        .unwrap();
        let command = if yielded {
            "printf answer; printf 'warning one\\nwarning two\\n' >&2; while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done"
        } else {
            "printf answer; printf 'warning one\\nwarning two\\n' >&2"
        };
        let invocation = ProcessInvocation::new(
            "summary-override",
            json!({"command":command,"name":"custom-summary","run_async":yielded}).to_string(),
            Arc::new(templates),
        );
        let result = fixture
            .tool(ProcessToolKind::ExecCommand)
            .invoke(
                invocation,
                InvocationScope::new(fixture.security.clone(), (), &NeverCancelled),
            )
            .await
            .unwrap();
        let text = if yielded {
            let process = result.yielded_process.unwrap();
            live_text(
                process.stderr_path.as_ref().unwrap(),
                "warning one\nwarning two\n",
            )
            .await;
            fs::write(fixture.directory.0.join("release"), "").unwrap();
            let rows = fixture.sink.rows(1).await;
            let Row::Completion(message) = &rows[0] else {
                panic!("exec completion was emitted as monitor event")
            };
            message
                .text
                .strip_prefix("Shell process 'custom-summary' completed.\n")
                .unwrap()
                .to_owned()
        } else {
            assert!(result.yielded_process.is_none());
            result.text
        };
        completed(&text, 0, "s\n[stdout]\nanswer\n[stderr]\ncustom-summary<2>");
        assert!(!text.contains("warning"), "{text}");
        fixture.finish().await;
    }
}

#[tokio::test]
async fn exec_stderr_summary_preserves_combined_output_spill() {
    let fixture = Fixture::new();
    let stdout = "o".repeat(33000);
    let stderr = "e".repeat(33000);
    let result = fixture
        .exec(json!({
            "command":"printf '%s' \"$OUT\"; printf '%s' \"$ERR\" >&2",
            "env":{"OUT":stdout,"ERR":stderr}
        }))
        .await;
    let execution = fixture
        .launcher
        .executions
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    let raw = execution.wait().await.unwrap();
    let path = raw.blob_path.as_ref().unwrap();
    let durable = fs::read_to_string(path).unwrap();
    let metadata = format!(
        "The blob is {} with {} lines; use the read tool to read it back.",
        spill_limit_text(durable.len()),
        durable.lines().count()
    );
    completed(
        &result.text,
        0,
        &format!(
            "s\nTool output exceeded 15 KiB and was saved to {}.\n{metadata}",
            path.display()
        ),
    );
    assert!(!result.text.contains("truncated"));
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!(
            "Process exited with code 0 after {:.2}s\n[stdout]\n{stdout}\n[stderr]\n{stderr}",
            raw.elapsed_milliseconds as f64 / 1000.0
        )
    );
    assert_eq!(
        fs::read_to_string(execution.stdout_path().unwrap()).unwrap(),
        stdout
    );
    assert_eq!(
        fs::read_to_string(execution.stderr_path().unwrap()).unwrap(),
        stderr
    );
    fixture.finish().await;
}

#[tokio::test]
async fn invalid_wrapper_arguments_have_source_exact_errors_and_never_launch() {
    let fixture = Fixture::new();
    for (kind, arguments, expected) in [
        (
            ProcessToolKind::ExecCommand,
            "{}",
            "error: Tool arguments require a string 'cmd'.",
        ),
        (
            ProcessToolKind::ExecCommand,
            "[]",
            "error: Tool arguments require a string 'cmd'.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":""}"#,
            "error: no command given",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","name":" "}"#,
            "error: process name must not be empty",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","yield_after_ms":10001}"#,
            "error: Tool argument 'yield_after_ms' is not supported.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","env":{"VALUE":1}}"#,
            "error: Tool argument 'env' must contain only string values.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","env":[]}"#,
            "error: Tool argument 'env' must be an object containing string values.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","env":{"":"value"}}"#,
            "error: Tool argument 'env' contains an invalid environment value.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","env":{"INVALID=NAME":"value"}}"#,
            "error: Tool argument 'env' contains an invalid environment value.",
        ),
        (
            ProcessToolKind::ExecCommand,
            r#"{"command":"true","env":{"VALUE":"\u0000"}}"#,
            "error: Tool argument 'env' contains an invalid environment value.",
        ),
        (
            ProcessToolKind::WriteStdin,
            "{}",
            "error: Tool arguments require a string 'name'.",
        ),
        (
            ProcessToolKind::WriteStdin,
            r#"{"name":"process"}"#,
            "error: Tool arguments require a string 'input'.",
        ),
        (
            ProcessToolKind::WriteStdin,
            r#"{"name":" ","input":""}"#,
            "error: process name must not be empty",
        ),
        (
            ProcessToolKind::InterruptProcess,
            "[]",
            "error: Tool arguments require a string 'name'.",
        ),
        (
            ProcessToolKind::InterruptProcess,
            r#"{"name":" "}"#,
            "error: process name must not be empty",
        ),
        (
            ProcessToolKind::InterruptProcess,
            r#"{"name":"x","signal":"9"}"#,
            "error: Tool argument 'signal' must be an integer.",
        ),
        (
            ProcessToolKind::InterruptProcess,
            r#"{"name":"x","signal":0}"#,
            "error: Tool argument 'signal' must be between 1 and 64.",
        ),
        (
            ProcessToolKind::InterruptProcess,
            r#"{"name":"x","signal":65}"#,
            "error: Tool argument 'signal' must be between 1 and 64.",
        ),
        (
            ProcessToolKind::Monitor,
            r#"{"command":"true"}"#,
            "error: description must not be empty",
        ),
        (
            ProcessToolKind::Monitor,
            r#"{"command":"","description":"d"}"#,
            "error: no command given",
        ),
        (
            ProcessToolKind::Monitor,
            r#"{"command":"true","description":"d","name":" "}"#,
            "error: process name must not be empty",
        ),
        (
            ProcessToolKind::Monitor,
            r#"{"command":"true","description":"d","timeout_ms":999}"#,
            "error: Tool argument 'timeout_ms' must be between 1000 and 1800000.",
        ),
        (
            ProcessToolKind::Monitor,
            r#"{"command":"true","description":"d","timeout_ms":1800001}"#,
            "error: Tool argument 'timeout_ms' must be between 1000 and 1800000.",
        ),
    ] {
        let result = fixture.invoke_json(kind, arguments).await;
        assert_eq!(result.text, expected, "{arguments}");
        assert!(result.yielded_process.is_none());
    }
    assert!(fixture.launcher.records.lock().unwrap().is_empty());
    assert!(fixture.owner.observe_snapshot().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn redundant_cd_executes_and_leading_sleep_rejections_do_not_reserve_names() {
    let fixture = Fixture::with_configuration("exec_command_strip_leading_sleep: false\n");
    let root = fixture.directory.0.to_str().unwrap();
    for (index, command) in [
        format!("cd {root} && pwd"),
        "cd . && pwd".into(),
        "cd $WORKDIR && pwd".into(),
        "cd ${WORKDIR} && pwd".into(),
        format!("cd \"{root}\" && pwd"),
    ]
    .into_iter()
    .enumerate()
    {
        let result = fixture.exec(json!({"command":command})).await;
        completed(&result.text, 0, &format!("s\n[stdout]\n{root}\n"));
        assert_eq!(result.steers.len(), usize::from(index == 0));
        if index == 0 {
            assert!(result.steers[0].contains(root));
            assert!(result.steers[0].contains("consumes tokens unnecessarily"));
        }
    }
    let launched = fixture.launcher.records.lock().unwrap().len();
    for command in [
        "sleep 30",
        "sleep",
        "   \tsleep 1",
        "sleep;echo done",
        "sleep 1 && echo done",
        "sleep 1\nprintf done",
    ] {
        let result = fixture
            .exec(json!({"command":command,"name":"not-reserved","run_async":true}))
            .await;
        assert_eq!(
            result.text,
            "error: Do not start an exec_command command with 'sleep'. Use the wait tool to pause instead."
        );
        assert!(result.yielded_process.is_none());
    }
    assert_eq!(fixture.launcher.records.lock().unwrap().len(), launched);
    let reused = fixture
        .exec(json!({"command":"printf free","name":"not-reserved"}))
        .await;
    completed(&reused.text, 0, "s\n[stdout]\nfree");
    let sub = fixture.directory.0.join("sub");
    fs::create_dir(&sub).unwrap();
    let changed = fixture.exec(json!({"command":"cd sub && pwd"})).await;
    completed(
        &changed.text,
        0,
        &format!("s\n[stdout]\n{}\n", sub.display()),
    );
    let trailing = fixture
        .exec(json!({"command":format!("printf x && cd {root}")}))
        .await;
    completed(&trailing.text, 0, "s\n[stdout]\nx");
    let embedded = fixture
        .exec(json!({"command":"printf x; sleep 0.05; printf y"}))
        .await;
    completed(&embedded.text, 0, "s\n[stdout]\nxy");
    let waited = fixture
        .exec(json!({"command":"wait && printf waited"}))
        .await;
    completed(&waited.text, 0, "s\n[stdout]\nwaited");
    let qualified = fixture.exec(json!({"command":"command sleep 0"})).await;
    assert!(
        qualified
            .text
            .starts_with("Process exited with code 0 after ")
    );
    assert!(!qualified.text.contains("[stdout]") && !qualified.text.contains("[stderr]"));
    let sleepy = fixture.exec(json!({"command":"sleepy 2"})).await;
    assert!(sleepy.text.starts_with("Process exited with code "));
    assert!(
        !sleepy
            .text
            .contains("Do not start an exec_command command with 'sleep'")
    );
    fixture.finish().await;
}

#[tokio::test]
async fn redundant_cd_steer_is_configurable_once_per_session_across_concurrent_calls() {
    let fixture = Fixture::with_configuration(
        "prompt_templates:\n  exec-command.redundant-cd:\n    template: 'Avoid redundant cd to {target}.'\n",
    );
    let normal = fixture.exec(json!({"command":"printf normal"})).await;
    completed(&normal.text, 0, "s\n[stdout]\nnormal");
    assert!(normal.steers.is_empty());
    fs::create_dir(fixture.directory.0.join("sub")).unwrap();
    let changed = fixture
        .exec(json!({"command":"cd sub && printf elsewhere"}))
        .await;
    completed(&changed.text, 0, "s\n[stdout]\nelsewhere");
    assert!(changed.steers.is_empty());
    let (first, second) = tokio::join!(
        fixture.exec(json!({"command":"cd . && printf first"})),
        fixture.exec(json!({"command":"cd . && printf second"})),
    );
    completed(&first.text, 0, "s\n[stdout]\nfirst");
    completed(&second.text, 0, "s\n[stdout]\nsecond");
    let steers = first
        .steers
        .into_iter()
        .chain(second.steers)
        .collect::<Vec<_>>();
    assert_eq!(steers, ["Avoid redundant cd to .."]);
    let subsequent = fixture
        .exec(json!({"command":"cd . && printf later"}))
        .await;
    completed(&subsequent.text, 0, "s\n[stdout]\nlater");
    assert!(subsequent.steers.is_empty());

    let other_session = Fixture::new();
    let independent = other_session
        .exec(json!({"command":"cd . && printf independent"}))
        .await;
    completed(&independent.text, 0, "s\n[stdout]\nindependent");
    assert_eq!(independent.steers.len(), 1);
    fixture.finish().await;
    other_session.finish().await;
}

#[tokio::test]
async fn disabled_sleep_check_runs_sleep_commands() {
    let fixture = Fixture::with_configuration(
        "exec_command_reject_sleep: false\nexec_command_strip_leading_sleep: false\n",
    );
    let result = fixture
        .exec(json!({"command":"sleep 0 && printf awake"}))
        .await;
    completed(&result.text, 0, "s\n[stdout]\nawake");
    assert!(result.steers.is_empty());
    assert_eq!(fixture.launcher.records.lock().unwrap().len(), 1);
    fixture.finish().await;
}

#[tokio::test]
async fn leading_sleep_filter_runs_the_remaining_command_and_steers_each_time() {
    let fixture = Fixture::new();
    for _ in 0..2 {
        let result = fixture
            .exec(json!({"command":"sleep 0 && printf awake"}))
            .await;
        completed(&result.text, 0, "s\n[stdout]\nawake");
        assert_eq!(result.steers.len(), 1);
        assert!(result.steers[0].contains("sleep command was filtered"));
        assert!(result.steers[0].contains("wait tool instead"));
    }
    fixture.finish().await;
}

#[tokio::test]
async fn leading_sleep_filter_preserves_bash_lists_expansions_and_redirections() {
    let fixture = Fixture::with_configuration(
        "exec_command_strip_leading_sleep: true\nexec_command_reject_sleep: false\nprompt_templates:\n  exec-command.sleep-filtered:\n    template: 'Sleep was filtered. Use wait instead.'\n",
    );
    let bin = fixture.directory.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let sleep = bin.join("sleep");
    fs::write(
        &sleep,
        format!(
            "#!{}\nprintf unfiltered-sleep\n",
            fixture.launcher.shell.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&sleep, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (command, expected) in [
        ("sleep 30 && printf awake", "awake"),
        ("sleep 30; printf awake", "awake"),
        ("sleep 30\nprintf awake", "awake"),
        ("sleep 30 || printf unexpected", ""),
        ("sleep 30", ""),
        ("sleep 30 | cat", ""),
        ("sleep 30 |& cat", ""),
        ("  sleep '30; printf unexpected' && printf awake", "awake"),
        (
            "sleep \"$(printf expanded > \"$WORKDIR/expanded\")\" && printf awake",
            "awake",
        ),
        (
            "sleep 30 > \"$WORKDIR/sleep-output\"; printf awake",
            "awake",
        ),
    ] {
        let result = fixture
            .exec(json!({"command":command,"env":{"PATH":path,"POSIXLY_CORRECT":"1"}}))
            .await;
        assert!(
            result.text.starts_with("Process exited with code 0 after "),
            "{command}: {}",
            result.text
        );
        if expected.is_empty() {
            assert!(
                !result.text.contains("[stdout]"),
                "{command}: {}",
                result.text
            );
        } else {
            completed(&result.text, 0, &format!("s\n[stdout]\n{expected}"));
        }
        assert_eq!(
            result.steers,
            ["Sleep was filtered. Use wait instead."],
            "{command}"
        );
    }
    let redirect_failure = fixture
        .exec(json!({
            "command":"sleep 30 > \"$WORKDIR/missing/output\"; printf survived",
            "env":{"PATH":path,"POSIXLY_CORRECT":"1"},
        }))
        .await;
    assert!(
        redirect_failure
            .text
            .starts_with("Process exited with code 0 after ")
    );
    assert!(redirect_failure.text.contains("[stdout]\nsurvived"));
    assert_eq!(
        redirect_failure.steers,
        ["Sleep was filtered. Use wait instead."]
    );
    assert_eq!(
        fs::read_to_string(fixture.directory.0.join("expanded")).unwrap(),
        "expanded"
    );
    assert_eq!(
        fs::read_to_string(fixture.directory.0.join("sleep-output")).unwrap(),
        ""
    );
    for (command, expected) in [
        ("printf 'sleep 30'", "sleep 30"),
        ("printf before; sleep 30", "beforeunfiltered-sleep"),
        ("(sleep 30)", "unfiltered-sleep"),
        ("SLEEP=1 sleep 30", "unfiltered-sleep"),
        ("command sleep 30", "unfiltered-sleep"),
        ("printf '%s' \"$(sleep 30)\"", "unfiltered-sleep"),
    ] {
        let result = fixture
            .exec(json!({"command":command,"env":{"PATH":path}}))
            .await;
        completed(&result.text, 0, &format!("s\n[stdout]\n{expected}"));
        assert!(result.steers.is_empty(), "{command}");
    }
    let launched = fixture.launcher.records.lock().unwrap().len();
    let invalid = fixture.exec(json!({"command":"sleep 30 && ("})).await;
    assert!(invalid.text.contains("invalid Bash syntax"));
    assert_eq!(fixture.launcher.records.lock().unwrap().len(), launched);
    fixture.finish().await;
}

#[tokio::test]
async fn pipe_yield_live_paths_metadata_claim_duplicate_and_reuse_are_real_owner_state() {
    let fixture = Fixture::new();
    let command = "printf before; printf problem >&2; while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; printf after";
    let initial = fixture.exec(json!({"command":command,"name":" live-pipe ","description":"stable streams","run_async":true})).await;
    let yielded = initial.yielded_process.unwrap();
    assert_eq!(yielded.name, "live-pipe");
    assert_eq!(yielded.activity_kind, ActivityKind::Execution);
    let stdout = yielded.stdout_path.as_ref().unwrap();
    let stderr = yielded.stderr_path.as_ref().unwrap();
    assert!(stdout.is_absolute() && stderr.is_absolute());
    assert!(
        stdout.starts_with(&fixture.launcher.blobs) && stderr.starts_with(&fixture.launcher.blobs)
    );
    assert_eq!(
        initial.text,
        format!(
            "Process yielded and is still running.\nprocess_name: live-pipe\nUse the wait tool to wait for completion.\nProcess output is streaming at these paths.\nstdout: {}\nstderr: {}",
            stdout.display(),
            stderr.display()
        )
    );
    live_text(stdout, "before").await;
    live_text(stderr, "problem").await;
    let inventory = fixture.owner.capture_inventory();
    assert_eq!(
        inventory.inventory_instance_id,
        yielded.inventory_instance_id
    );
    assert!(inventory.revision >= yielded.visible_revision);
    let state = &inventory.processes[0];
    assert_eq!(state.process_id, yielded.process_id);
    assert_eq!(state.command, command);
    assert_eq!(state.description, "stable streams");
    assert_eq!(state.origin_tool_call_id, "wrapper-call");
    assert_eq!(state.owner_agent_session_id, fixture.owner.session_id());
    assert_eq!(state.owner_agent_name, "wrapper-fixture");
    assert_eq!(state.parent_agent_session_id, "parent-session");
    assert_eq!(state.parent_agent_name, "parent");
    assert_eq!(state.depth, 1);
    assert_eq!(fixture.owner.observe_active()[0].name, "live-pipe");
    let duplicate = fixture
        .exec(json!({"command":"printf duplicate","name":"live-pipe"}))
        .await;
    assert_eq!(
        duplicate.text,
        "error: Shell process name 'live-pipe' is already reserved."
    );
    assert_eq!(fixture.launcher.records.lock().unwrap().len(), 1);
    let repeated = fixture
        .owner
        .claim("live-pipe")
        .await
        .unwrap()
        .wait(
            Some(Duration::ZERO),
            Box::pin(std::future::pending()),
            &NeverCancelled,
        )
        .await
        .unwrap();
    assert_eq!(repeated.format(&fixture.templates).unwrap(), initial.text);
    assert_eq!(
        repeated.yielded_process.as_ref().unwrap().stdout_path,
        yielded.stdout_path
    );
    let claim = fixture.owner.claim("live-pipe").await.unwrap();
    fs::write(fixture.directory.0.join("release"), "").unwrap();
    let complete = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    completed(
        &complete.format(&fixture.templates).unwrap(),
        0,
        "s\n[stdout]\nbeforeafter\n[stderr]\nproblem",
    );
    assert_eq!(fs::read_to_string(stdout).unwrap(), "beforeafter");
    assert_eq!(fs::read_to_string(stderr).unwrap(), "problem");
    let reused = fixture
        .exec(json!({"command":"printf reused","name":"live-pipe"}))
        .await;
    completed(&reused.text, 0, "s\n[stdout]\nreused");
    assert!(fixture.owner.observe_active().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn yielded_exec_delivers_real_completion_and_generates_an_omitted_name() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 20000\n");
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.exec(json!({"command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; printf done; exit 7","description":"background job","run_async":true})),
    )
    .await
    .expect("run_async waited for the configured automatic yield time");
    let yielded = result.yielded_process.unwrap();
    assert!(yielded.name.starts_with("shell-"));
    assert!(
        result
            .text
            .contains("Process yielded and is still running.")
    );
    assert!(
        result
            .text
            .contains(&format!("process_name: {}", yielded.name))
    );
    assert!(
        result
            .text
            .contains("Use the wait tool to wait for completion.")
    );
    assert_eq!(fixture.owner.observe_active().len(), 1);
    fs::write(fixture.directory.0.join("release"), "").unwrap();
    let rows = fixture.sink.rows(1).await;
    let Row::Completion(message) = &rows[0] else {
        panic!("exec completion was emitted as monitor event")
    };
    assert!(!message.message_id.is_empty());
    assert_eq!(message.owner_agent_session_id, fixture.owner.session_id());
    assert_eq!(message.process_name, yielded.name);
    assert_eq!(
        message.activity_description,
        format!("process {} completion", yielded.name)
    );
    assert_eq!(message.delivery, Delivery::DELIVERY_STEER);
    assert_eq!(message.input_source, InputSource::INPUT_SOURCE_PROCESS);
    assert!(message.text.starts_with(&format!(
        "Shell process '{}' completed.\nProcess exited with code 7 after ",
        yielded.name
    )));
    assert!(message.text.ends_with("s\n[stdout]\ndone"));
    assert!(fixture.owner.observe_active().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn qualification_routes_only_slash_names_and_signal_targets_fixture_processes() {
    let target = Fixture::new();
    let caller = Fixture::new();
    target
        .exec(json!({"command":"printf ''; sleep 30","name":"qualified-signal","run_async":true}))
        .await;
    caller.resolver.route(
        "/root/target/qualified-signal",
        &target.owner,
        "qualified-signal",
    );
    let bare = caller
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"qualified-signal","signal":9}),
        )
        .await;
    assert_eq!(
        bare.text,
        "error: Unknown shell process 'qualified-signal'."
    );
    assert!(caller.resolver.calls.lock().unwrap().is_empty());
    let claim = target.owner.claim("qualified-signal").await.unwrap();
    let signaled = caller
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":" /root/target/qualified-signal ","signal":9}),
        )
        .await;
    // The held physical claim cannot be bypassed by another owner's wrapper.
    assert_eq!(
        signaled.text,
        "error: Shell process 'qualified-signal' is already being waited for."
    );
    drop(claim);
    let signaled = caller
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"/root/target/qualified-signal","signal":9}),
        )
        .await;
    assert_eq!(
        signaled.text,
        "Signal 9 sent to shell process 'qualified-signal'."
    );
    let rows = target.sink.rows(1).await;
    let Row::Completion(message) = &rows[0] else {
        panic!("wrong completion source")
    };
    assert!(message.text.contains("Process exited with code 137 after "));
    for kind in [
        ProcessToolKind::WriteStdin,
        ProcessToolKind::InterruptProcess,
    ] {
        let result = caller
            .invoke(kind, json!({"name":"missing/process","input":""}))
            .await;
        assert_eq!(result.text, "error: resource owner unavailable");
    }
    assert_eq!(
        *caller.resolver.calls.lock().unwrap(),
        [
            "/root/target/qualified-signal",
            "/root/target/qualified-signal",
            "missing/process",
            "missing/process"
        ]
    );
    target.finish().await;
    caller.finish().await;
}

#[tokio::test]
async fn environment_survives_yield_and_the_completed_name_can_be_reused() {
    let fixture = Fixture::new();
    let initial = fixture.exec(json!({"command":"while [ ! -f \"$WORKDIR/release\" ]; do sleep 0.02; done; printf '%s' \"$LATER_VALUE\"","env":{"LATER_VALUE":"later"},"name":"later","run_async":true})).await;
    assert!(
        initial
            .text
            .starts_with("Process yielded and is still running.\nprocess_name: later\nUse the wait tool to wait for completion.\nProcess output is streaming at these paths.\nstdout: ")
    );
    assert!(initial.text.contains("\nstderr: "));
    let claim = fixture.owner.claim("later").await.unwrap();
    fs::write(fixture.directory.0.join("release"), "").unwrap();
    let waited = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    completed(
        &waited.format(&fixture.templates).unwrap(),
        0,
        "s\n[stdout]\nlater",
    );
    let reused = fixture
        .exec(json!({"command":"printf reused","name":"later"}))
        .await;
    completed(&reused.text, 0, "s\n[stdout]\nreused");
    assert_eq!(
        fixture.launcher.records.lock().unwrap()[0]
            .request
            .environment,
        vec![("LATER_VALUE".into(), "later".into())]
    );
    fixture.finish().await;
}

#[tokio::test]
async fn interrupt_default_two_and_explicit_seventeen_then_nine_reach_real_processes() {
    let fixture = Fixture::new();
    // A background Cargo invocation can inherit SIGINT=SIG_IGN. The native
    // launcher preserves that disposition, so a successful signal send need
    // not terminate `sleep`. Reset only this fixture child via GNU env, then
    // wait for the handler's readiness output before sending the default signal.
    let started = fixture
        .exec(json!({
            "command":r#"exec env --default-signal=INT "$T57_SIGNAL_SHELL" --noprofile --norc -c 'trap "printf interrupted; exit 42" INT; printf ready; while :; do sleep 0.02; done'"#,
            "env":{"T57_SIGNAL_SHELL":fixture.launcher.shell.to_str().unwrap()},
            "name":"default-signal",
            "run_async":true
        }))
        .await;
    let yielded = started.yielded_process.unwrap();
    live_text(yielded.stdout_path.as_ref().unwrap(), "ready").await;
    let default = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"default-signal"}),
        )
        .await;
    assert_eq!(
        default.text,
        "Signal 2 sent to shell process 'default-signal'."
    );
    let rows = fixture.sink.rows(1).await;
    let Row::Completion(message) = &rows[0] else {
        panic!("signal completion was not ordinary completion")
    };
    assert_eq!(message.process_name, "default-signal");
    assert!(message.text.contains("Process exited with code 42 after "));
    assert!(message.text.ends_with("s\n[stdout]\nreadyinterrupted"));
    fixture
        .exec(json!({"command":"printf ''; sleep 30","name":"running","run_async":true}))
        .await;
    let signal = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"running","signal":17}),
        )
        .await;
    assert_eq!(signal.text, "Signal 17 sent to shell process 'running'.");
    let killed = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"running","signal":9}),
        )
        .await;
    assert_eq!(killed.text, "Signal 9 sent to shell process 'running'.");
    let rows = fixture.sink.rows(2).await;
    let Row::Completion(message) = &rows[1] else {
        panic!("kill completion was not ordinary completion")
    };
    assert!(message.text.contains("Process exited with code 137 after "));
    let reused = fixture
        .exec(json!({"command":"printf restarted","name":"running"}))
        .await;
    completed(&reused.text, 0, "s\n[stdout]\nrestarted");
    fixture.finish().await;
}

#[tokio::test]
async fn cancellation_releases_observation_but_keeps_the_real_process_owned() {
    let fixture = Fixture::new();
    fixture
        .exec(json!({"command":"printf ''; sleep 30","name":"cancel-observation","run_async":true}))
        .await;
    let cancellation = ProcessLifetime::default();
    cancellation.cancel();
    let result = fixture
        .tool(ProcessToolKind::WriteStdin)
        .invoke(
            ProcessInvocation::new(
                "cancelled-call",
                r#"{"name":"cancel-observation","input":""}"#,
                fixture.templates.clone(),
            ),
            InvocationScope::new(fixture.security.clone(), (), &cancellation),
        )
        .await;
    assert!(matches!(result, Err(OperationError::Cancelled)));
    assert_eq!(fixture.owner.observe_active().len(), 1);
    assert!(fixture.sink.rows.lock().unwrap().is_empty());
    let signal = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"cancel-observation","signal":9}),
        )
        .await;
    assert_eq!(
        signal.text,
        "Signal 9 sent to shell process 'cancel-observation'."
    );
    fixture.sink.rows(1).await;
    fixture.finish().await;
}

#[tokio::test]
async fn parallel_safety_uses_configured_read_only_prefixes_not_names_or_environment() {
    let fixture = Fixture::new();
    let tool = fixture.tool(ProcessToolKind::ExecCommand);
    assert_eq!(
        tool.parallel_safety(&ProcessInvocation::new(
            "parallel",
            r#"{"command":"git status","env":{"VALUE":"x"}}"#,
            fixture.templates.clone(),
        )),
        ParallelSafety::ParallelSafe
    );
    assert_eq!(
        tool.parallel_safety(&ProcessInvocation::new(
            "parallel",
            r#"{"command":"printf mutation > file"}"#,
            fixture.templates.clone(),
        )),
        ParallelSafety::Sequential
    );
    assert_eq!(
        tool.parallel_safety(&ProcessInvocation::new(
            "parallel",
            r#"{"command":"git status","name":" "}"#,
            fixture.templates.clone(),
        )),
        ParallelSafety::Sequential
    );
    assert_eq!(
        tool.parallel_safety(&ProcessInvocation::new(
            "parallel",
            "[]",
            fixture.templates.clone()
        )),
        ParallelSafety::Sequential
    );
    for kind in [
        ProcessToolKind::WriteStdin,
        ProcessToolKind::InterruptProcess,
        ProcessToolKind::Monitor,
    ] {
        assert_eq!(
            fixture.tool(kind).parallel_safety(&ProcessInvocation::new(
                "parallel",
                "{}",
                fixture.templates.clone(),
            )),
            ParallelSafety::Sequential
        );
    }
    assert!(fixture.launcher.records.lock().unwrap().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn real_pty_stdin_and_empty_poll_consume_each_output_segment_once() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 500\n");
    let initial = fixture.exec(json!({"command":"printf first; IFS= read -r line; printf 'received:%s' \"$line\"; exit 7","name":"interactive","tty":true})).await;
    let yielded = initial.yielded_process.unwrap();
    assert!(yielded.stdout_path.is_none() && yielded.stderr_path.is_none());
    assert!(initial.text.contains("first"));
    assert!(!initial.text.contains("READY"));
    let complete = fixture
        .invoke(
            ProcessToolKind::WriteStdin,
            json!({"name":" interactive ","input":"hello\n","yield_after_ms":2000}),
        )
        .await;
    assert!(complete.yielded_process.is_none());
    assert!(
        complete
            .text
            .starts_with("Process exited with code 7 after ")
    );
    assert!(complete.text.contains("received:hello"));
    assert!(!complete.text.contains("first") && !complete.text.contains("READY"));
    assert_eq!(
        fixture.launcher.records.lock().unwrap()[0]
            .request
            .terminal_mode,
        TerminalMode::PseudoTerminal
    );

    let initial = fixture.exec(json!({"command":"printf first; while [ ! -f \"$WORKDIR/release-second\" ]; do sleep 0.02; done; printf second; sleep 30","name":"poll","tty":true})).await;
    assert!(initial.text.contains("first"));
    fs::write(fixture.directory.0.join("release-second"), "").unwrap();
    let poll = fixture
        .invoke(
            ProcessToolKind::WriteStdin,
            json!({"name":"poll","input":"","yield_after_ms":500}),
        )
        .await;
    assert!(poll.yielded_process.is_none());
    assert!(poll.text.contains("second"));
    assert!(!poll.text.contains("first"));
    let signal = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"poll","signal":9}),
        )
        .await;
    assert_eq!(signal.text, "Signal 9 sent to shell process 'poll'.");
    fixture.finish().await;
}

#[tokio::test]
async fn pipe_stdin_error_preserves_the_process_claim_for_later_signal() {
    let fixture = Fixture::new();
    fixture
        .exec(json!({"command":"printf ''; sleep 30","name":"pipe-input","run_async":true}))
        .await;
    let result = fixture
        .invoke(
            ProcessToolKind::WriteStdin,
            json!({"name":"pipe-input","input":"hello","yield_after_ms":0}),
        )
        .await;
    assert_eq!(
        result.text,
        "error: Standard input is available only for pseudo-terminal processes."
    );
    assert!(result.yielded_process.is_none());
    let signal = fixture
        .invoke(
            ProcessToolKind::InterruptProcess,
            json!({"name":"pipe-input","signal":9}),
        )
        .await;
    assert_eq!(signal.text, "Signal 9 sent to shell process 'pipe-input'.");
    fixture.sink.rows(1).await;
    fixture.finish().await;
}

#[tokio::test]
async fn oversized_exec_output_is_really_spilled_into_the_fixture_blob_directory() {
    let fixture = Fixture::new();
    let result = fixture
        .exec(json!({"command":"for ((i=0;i<70000;i++)); do printf x; done"}))
        .await;
    assert!(result.text.starts_with("Process exited with code 0 after "));
    let notice = "\nTool output exceeded 15 KiB and was saved to ";
    let (_, rest) = result
        .text
        .split_once(notice)
        .expect("missing real output-spill notice");
    // One 70k line exceeds the preview budget, so only the notice renders.
    assert!(!result.text.contains("Preview of saved output"));
    let path = Path::new(rest.lines().next().unwrap().strip_suffix('.').unwrap());
    assert!(path.is_absolute());
    assert_eq!(path.parent(), Some(fixture.launcher.blobs.as_path()));
    let durable = fs::read_to_string(path).unwrap();
    assert!(durable.starts_with("Process exited with code 0 after "));
    assert!(durable.ends_with(&format!("\n[stdout]\n{}", "x".repeat(70000))));
    assert_eq!(
        rest.lines().nth(1).unwrap(),
        format!(
            "The blob is {} with {} lines; use the read tool to read it back.",
            spill_limit_text(durable.len()),
            durable.lines().count()
        )
    );
    fixture.finish().await;
    assert!(path.is_file(), "settlement must retain durable output");
}

#[tokio::test]
async fn multiline_exec_spill_renders_the_templated_preview() {
    let fixture = Fixture::new();
    let result = fixture
        .exec(json!({"command":"for ((i=0;i<70000;i++)); do printf 'line-%04d\\n' $i; done"}))
        .await;
    assert!(result.text.starts_with("Process exited with code 0 after "));
    assert!(
        result
            .text
            .contains("\nTool output exceeded 15 KiB and was saved to ")
    );
    let preview = result
        .text
        .split_once("\nPreview of saved output:\n")
        .expect("spilled multiline output must render the preview block")
        .1;
    let expected = "line-0000\nline-0001\nline-0002\nline-0003\nline-0004\n\
                    <69990 lines omitted to save context>\n\
                    line-69995\nline-69996\nline-69997\nline-69998\nline-69999";
    assert_eq!(preview, expected);
    fixture.finish().await;
}

#[tokio::test]
async fn default_process_limit_keeps_output_near_fifteen_kib_inline_and_previews_larger_output() {
    let fixture = Fixture::new();
    let inline = fixture.exec(json!({"command":"printf '%015000d' 0"})).await;
    completed(
        &inline.text,
        0,
        &format!("s\n[stdout]\n{}", "0".repeat(15000)),
    );
    let spilled = fixture.exec(json!({"command":"printf '%016384d' 0"})).await;
    assert!(spilled.text.contains("Tool output exceeded 15 KiB"));
    let preview = spilled
        .text
        .split_once("\nPreview of saved output:\n")
        .expect("output within the preview budget must render")
        .1;
    assert_eq!(preview, "0".repeat(16384));
    fixture.finish().await;
}

#[tokio::test]
async fn configured_process_spill_limit_drives_the_boundary() {
    let fixture = Fixture::with_configuration_and_spill_limit("", 100);
    let spilled = fixture
        .exec(json!({"command":"printf '%032d' 0; printf '%032d' 0; printf '%032d' 0; printf '%032d' 0"}))
        .await;
    assert!(
        spilled
            .text
            .starts_with("Process exited with code 0 after ")
    );
    let (_, tail) = spilled
        .text
        .split_once("\nTool output exceeded 100 B and was saved to ")
        .expect("custom configured limit must spill and render its own limit text");
    let path = Path::new(tail.lines().next().unwrap().strip_suffix('.').unwrap());
    assert!(spilled.text.contains("Preview of saved output:"));
    let output = "00000000000000000000000000000000".repeat(4);
    let durable = fs::read_to_string(path).unwrap();
    assert!(durable.starts_with("Process exited with code 0 after "));
    assert!(durable.ends_with(&format!("\n[stdout]\n{output}")));
    let inline = fixture.exec(json!({"command":"printf tiny"})).await;
    completed(&inline.text, 0, "s\n[stdout]\ntiny");
    fixture.finish().await;
}

#[tokio::test]
async fn exec_spill_with_empty_stdout_previews_stderr() {
    let fixture = Fixture::new();
    let result = fixture
        .exec(json!({"command":"for ((i=0;i<70000;i++)); do printf 'err-%04d\\n' $i >&2; done"}))
        .await;
    assert!(result.text.starts_with("Process exited with code 0 after "));
    let preview = result
        .text
        .split_once("\nPreview of saved output:\n")
        .expect("empty stdout must feed the preview from stderr")
        .1;
    assert_eq!(
        preview,
        "err-0000\nerr-0001\nerr-0002\nerr-0003\nerr-0004\n\
         <69990 lines omitted to save context>\n\
         err-69995\nerr-69996\nerr-69997\nerr-69998\nerr-69999"
    );
    assert!(!result.text.contains("\n[stdout]"));
    fixture.finish().await;
}

#[tokio::test]
async fn qualified_stdin_uses_the_resolved_real_pty_owner() {
    let target = Fixture::new();
    let caller = Fixture::new();
    let initial = target.exec(json!({"command":"IFS= read -r line; printf 'qualified:%s' \"$line\"","name":"qualified-input","run_async":true,"tty":true})).await;
    assert!(initial.yielded_process.is_some());
    caller.resolver.route(
        "parent/parent/target/qualified-input",
        &target.owner,
        "qualified-input",
    );
    let result = caller.invoke(ProcessToolKind::WriteStdin, json!({"name":"parent/parent/target/qualified-input","input":"hello\n","yield_after_ms":2000})).await;
    assert!(result.text.starts_with("Process exited with code 0 after "));
    assert!(result.text.contains("qualified:hello"));
    assert!(result.yielded_process.is_none());
    assert_eq!(
        *caller.resolver.calls.lock().unwrap(),
        ["parent/parent/target/qualified-input"]
    );
    target.finish().await;
    caller.finish().await;
}

fn row_text(row: &Row) -> &str {
    match row {
        Row::Event(event) => &event.text,
        Row::Completion(message) => &message.text,
    }
}

async fn monitor_case(arguments: Value, interrupt: bool, expected: &[&str]) {
    let fixture = Fixture::new();
    let started = fixture.invoke(ProcessToolKind::Monitor, arguments).await;
    let yielded = started.yielded_process.unwrap();
    assert_eq!(yielded.name, "watch");
    assert_eq!(yielded.activity_kind, ActivityKind::Monitor);
    assert!(yielded.stdout_path.as_ref().unwrap().is_file());
    let stderr = yielded.stderr_path.as_ref().unwrap();
    assert_eq!(
        started.text,
        format!(
            "Monitor watch started. Each stdout line arrives as a notification while you continue your work. A monitor keeps this turn open while it runs. To stop it early, use interrupt_process.\nThe monitor writes stderr to {}. stderr does not produce events.",
            stderr.display()
        )
    );
    assert_eq!(
        fixture.owner.observe_active().len(),
        1,
        "monitor must keep the turn open while running"
    );
    assert_eq!(
        fixture.launcher.records.lock().unwrap()[0]
            .request
            .terminal_mode,
        TerminalMode::Pipe
    );
    if interrupt {
        let inventory = fixture.owner.capture_inventory();
        assert_eq!(inventory.processes[0].activity_kind, ActivityKind::Monitor);
        fixture.sink.rows(1).await;
        let result = fixture
            .invoke(
                ProcessToolKind::InterruptProcess,
                json!({"name":"watch","signal":15}),
            )
            .await;
        assert_eq!(result.text, "Signal 15 sent to shell process 'watch'.");
    }
    let rows = fixture.sink.rows(expected.len()).await;
    assert_eq!(rows.iter().map(row_text).collect::<Vec<_>>(), expected);
    for row in &rows[..rows.len() - 1] {
        let Row::Event(event) = row else {
            panic!("monitor event was sent as ordinary completion")
        };
        assert_eq!(event.source, MonitorInputSource::Monitor);
        assert_eq!(event.delivery, MonitorDelivery::Steer);
        assert_eq!(event.activity_name, "watch");
    }
    let Row::Completion(completion) = rows.last().unwrap() else {
        panic!("monitor terminal row was not ordinary completion")
    };
    assert_eq!(completion.delivery, Delivery::DELIVERY_STEER);
    assert_eq!(completion.input_source, InputSource::INPUT_SOURCE_PROCESS);
    assert_eq!(completion.process_name, "watch");
    assert!(fixture.sink.failures.lock().unwrap().is_empty());
    assert!(fixture.owner.observe_active().is_empty());
    fixture.finish().await;
    assert_eq!(fixture.sink.rows.lock().unwrap().len(), expected.len());
}

#[tokio::test]
async fn monitor_streams_stdout_batches_not_stderr_then_reports_exit() {
    monitor_case(json!({"command":"printf 'a\\nb\\n'; sleep 1; echo c; echo hidden >&2; exit 3","description":"ticks","name":"watch"}), false, &[
        "Monitor watch (ticks):\na\nb",
        "Monitor watch (ticks):\nc",
        "Monitor watch (ticks) exited with code 3. Events delivered: 3.",
    ]).await;
}

#[tokio::test]
async fn monitor_interrupt_reports_real_signal_exit() {
    monitor_case(json!({"command":"echo ready; while true; do sleep 0.1; done","description":"ready","name":"watch"}), true, &[
        "Monitor watch (ready):\nready",
        "Monitor watch (ready) exited with code 143. Events delivered: 1.",
    ]).await;
}

#[tokio::test]
async fn monitor_silence_reaches_timeout_and_is_stopped() {
    monitor_case(json!({"command":"while true; do sleep 0.1; done","description":"idle","name":"watch","timeout_ms":1000}), false, &[
        "Monitor watch (idle) reached its 1000ms timeout and was stopped; start it again if you still need the watch. Events delivered: 0.",
    ]).await;
}

#[tokio::test]
async fn monitor_flood_is_stopped_without_delivering_the_flood() {
    monitor_case(json!({"command":"seq 1 500; while true; do sleep 0.1; done","description":"flood","name":"watch"}), false, &[
        "Monitor watch (flood) produced too many events and was stopped; start it again with a tighter filter. Events delivered: 0.",
    ]).await;
}

#[tokio::test]
async fn monitor_environment_identifier_checks_follow_the_source_wrapper_checks() {
    let fixture = Fixture::new();
    for (arguments, expected) in [
        (
            json!({"command":"","env":{"VALUE":"bad\u{0}value"}}),
            "error: no command given",
        ),
        (
            json!({"command":"true","env":{"":"x"}}),
            "error: description must not be empty",
        ),
        (
            json!({"command":"true","description":"d","name":" ","env":{"":"x"}}),
            "error: process name must not be empty",
        ),
        (
            json!({"command":"true","description":"d","timeout_ms":999,"env":{"":"x"}}),
            "error: Tool argument 'timeout_ms' must be between 1000 and 1800000.",
        ),
    ] {
        assert_eq!(
            fixture
                .invoke(ProcessToolKind::Monitor, arguments)
                .await
                .text,
            expected
        );
    }
    for environment in [
        json!({"":"x"}),
        json!({"INVALID=NAME":"x"}),
        json!({"VALUE":"bad\u{0}value"}),
    ] {
        let result = fixture
            .invoke(
                ProcessToolKind::Monitor,
                json!({"command":"true","description":"d","env":environment}),
            )
            .await;
        assert_eq!(
            result.text,
            "error: Tool argument 'env' contains an invalid environment value."
        );
    }
    assert!(fixture.launcher.records.lock().unwrap().is_empty());
    assert!(fixture.owner.capture_inventory().processes.is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn cancelling_an_active_exec_wait_releases_claim_without_detaching_ownership() {
    let fixture = Fixture::new();
    let cancellation = ProcessLifetime::default();
    let tool = fixture.tool(ProcessToolKind::ExecCommand);
    let wait = tool.invoke(
        ProcessInvocation::new("cancel-active", json!({"command":"while [ ! -f \"$WORKDIR/release-active\" ]; do sleep 0.01; done; printf survived","name":"active-wait"}).to_string(), fixture.templates.clone()),
        InvocationScope::new(fixture.security.clone(), (), &cancellation),
    );
    let cancel = async {
        tokio::time::timeout(LIMIT, async {
            while fixture.owner.capture_inventory().processes.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancellation.cancel();
    };
    let (result, ()) = tokio::join!(wait, cancel);
    assert!(matches!(result, Err(OperationError::Cancelled)));
    assert_eq!(fixture.owner.observe_active().len(), 1);
    let claim = fixture.owner.claim("active-wait").await.unwrap();
    fs::write(fixture.directory.0.join("release-active"), "").unwrap();
    let outcome = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    completed(
        &outcome.format(&fixture.templates).unwrap(),
        0,
        "s\n[stdout]\nsurvived",
    );
    fixture.finish().await;
}

#[tokio::test]
async fn precancelled_exec_keeps_the_started_process_owned_until_observed() {
    let fixture = Fixture::new();
    let cancellation = ProcessLifetime::default();
    cancellation.cancel();
    let result = fixture.tool(ProcessToolKind::ExecCommand).invoke(
        ProcessInvocation::new("precancelled", json!({"command":"while [ ! -f \"$WORKDIR/release-pre\" ]; do sleep 0.01; done; printf complete","name":"precancelled"}).to_string(), fixture.templates.clone()),
        InvocationScope::new(fixture.security.clone(), (), &cancellation),
    ).await;
    assert!(matches!(result, Err(OperationError::Cancelled)));
    assert_eq!(fixture.owner.observe_active().len(), 1);
    let claim = fixture.owner.claim("precancelled").await.unwrap();
    fs::write(fixture.directory.0.join("release-pre"), "").unwrap();
    let outcome = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    completed(
        &outcome.format(&fixture.templates).unwrap(),
        0,
        "s\n[stdout]\ncomplete",
    );
    fixture.finish().await;
}

#[tokio::test]
async fn precancelled_interrupt_does_not_signal_or_consume_the_owner() {
    let fixture = Fixture::new();
    fixture.exec(json!({"command":"while true; do sleep 0.05; done","name":"no-signal","run_async":true})).await;
    let cancellation = ProcessLifetime::default();
    cancellation.cancel();
    let result = fixture
        .tool(ProcessToolKind::InterruptProcess)
        .invoke(
            ProcessInvocation::new(
                "cancel-signal",
                r#"{"name":"no-signal","signal":9}"#,
                fixture.templates.clone(),
            ),
            InvocationScope::new(fixture.security.clone(), (), &cancellation),
        )
        .await;
    assert!(matches!(result, Err(OperationError::Cancelled)));
    let claim = fixture.owner.claim("no-signal").await.unwrap();
    assert!(!claim.process().completed());
    claim.send_signal(9, &NeverCancelled).unwrap();
    fixture.sink.rows(1).await;
    fixture.finish().await;
}

#[tokio::test]
async fn monitor_ignores_the_invocation_token_and_owns_a_separate_report() {
    let fixture = Fixture::new();
    let cancellation = ProcessLifetime::default();
    cancellation.cancel();
    let result = fixture.tool(ProcessToolKind::Monitor).invoke(
        ProcessInvocation::new("cancel-monitor", r#"{"command":"printf 'token-independent\\n'","description":"own lifetime","name":"token-watch"}"#, fixture.templates.clone()),
        InvocationScope::new(fixture.security.clone(), (), &cancellation),
    ).await.unwrap();
    assert_eq!(
        result.yielded_process.unwrap().activity_kind,
        ActivityKind::Monitor
    );
    let rows = fixture.sink.rows(2).await;
    assert_eq!(
        row_text(&rows[0]),
        "Monitor token-watch (own lifetime):\ntoken-independent"
    );
    assert_eq!(
        row_text(&rows[1]),
        "Monitor token-watch (own lifetime) exited with code 0. Events delivered: 1."
    );
    fixture.finish().await;
}

#[tokio::test]
async fn invocation_error_templates_format_parser_errors() {
    let fixture = Fixture::new();
    let (_, templates) = PromptTemplateCatalog::from_content(
        "prompt_templates:\n  tool-result.error:\n    template: 'custom-error<{message}>'\n",
        &BTreeMap::from([(
            "HOME".into(),
            fixture.directory.0.to_string_lossy().into_owned(),
        )]),
    )
    .unwrap();
    let invocation = ProcessInvocation::new("custom-error", "{}", Arc::new(templates));
    let result = fixture
        .tool(ProcessToolKind::ExecCommand)
        .invoke(
            invocation,
            InvocationScope::new(fixture.security.clone(), (), &NeverCancelled),
        )
        .await
        .unwrap();
    assert_eq!(
        result.text,
        "custom-error<Tool arguments require a string 'cmd'.>"
    );
    assert!(fixture.launcher.records.lock().unwrap().is_empty());
    fixture.finish().await;
}

#[tokio::test]
async fn startup_failures_are_returned_without_fallback_and_do_not_reserve_names() {
    let fixture = Fixture::new();
    *fixture.launcher.failure.lock().unwrap() =
        Some((io::ErrorKind::Unsupported, "sandbox unavailable".into()));
    let result = fixture
        .exec(json!({"command":"printf must-not-run","name":"failed-start"}))
        .await;
    assert_eq!(result.text, "error: sandbox unavailable");
    assert!(result.yielded_process.is_none());
    assert_eq!(fixture.launcher.records.lock().unwrap().len(), 1);
    assert!(fixture.launcher.executions.lock().unwrap().is_empty());
    assert!(fixture.owner.capture_inventory().processes.is_empty());
    *fixture.launcher.failure.lock().unwrap() = Some((
        io::ErrorKind::Interrupted,
        "native startup interrupted".into(),
    ));
    let result = fixture
        .exec(json!({"command":"true","name":"failed-start"}))
        .await;
    assert_eq!(result.text, "error: native startup interrupted");
    *fixture.launcher.failure.lock().unwrap() = None;
    let result = fixture
        .exec(json!({"command":"printf reusable","name":"failed-start"}))
        .await;
    completed(&result.text, 0, "s\n[stdout]\nreusable");
    fixture.finish().await;
}

#[tokio::test]
async fn completed_pty_spilled_suffix_survives_incremental_transcript_cleanup() {
    let fixture = Fixture::with_configuration("exec_command_yield_after_ms: 100\n");
    let initial = fixture.exec(json!({"command":"printf prefix; while [ ! -f \"$WORKDIR/release-spill\" ]; do sleep 0.01; done; for ((i=0;i<70000;i++)); do printf x; done","name":"spill","tty":true})).await;
    assert!(initial.text.contains("prefix"));
    assert!(initial.yielded_process.is_some());
    let claim = fixture.owner.claim("spill").await.unwrap();
    fs::write(fixture.directory.0.join("release-spill"), "").unwrap();
    let outcome = tokio::time::timeout(
        LIMIT,
        claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    let result = outcome.result.unwrap();
    let path = result.blob_path.unwrap();
    let durable = fs::read_to_string(&path).unwrap();
    assert!(!durable.contains("prefix"));
    let (_, stdout) = durable.split_once("[stdout]\n").unwrap();
    assert_eq!(stdout.len(), 70000);
    assert!(stdout.bytes().all(|byte| byte == b'x'));
    fixture.finish().await;
    assert!(path.is_file());
    assert!(fs::read_dir(&fixture.launcher.blobs).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".process-")
    }));
}

struct RefusingGate;
impl CommandSafetyGate for RefusingGate {
    fn check<'a>(
        &'a self,
        _: &'a str,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<(), SafetyGateRefusal>> {
        Box::pin(async { Err(SafetyGateRefusal::new("blocked by test")) })
    }
}

struct AllowingGate;
impl CommandSafetyGate for AllowingGate {
    fn check<'a>(
        &'a self,
        _: &'a str,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<(), SafetyGateRefusal>> {
        Box::pin(async { Ok(()) })
    }
}

fn services_with_gate(
    fixture: &Fixture,
    gate: Option<Arc<dyn CommandSafetyGate>>,
) -> Arc<ProcessToolServices<PassThroughLauncher>> {
    let services = &fixture.services;
    Arc::new(ProcessToolServices {
        owner: Arc::clone(&services.owner),
        agent: services.agent.clone(),
        launcher: Arc::clone(&services.launcher),
        resolver: Arc::clone(&services.resolver),
        workspace: Arc::clone(&services.workspace),
        read_only_prefixes: services.read_only_prefixes.clone(),
        exec_command_yield_after: services.exec_command_yield_after,
        exec_command_policy: Arc::clone(&services.exec_command_policy),
        steer: Arc::clone(&services.steer),
        monitor_sink: Arc::clone(&services.monitor_sink),
        safety_gate: gate,
        output_assessor: None,
    })
}

#[tokio::test]
async fn exec_command_refuses_when_the_safety_gate_refuses() {
    let fixture = Fixture::new();
    let tool = ProcessToolFactory::new(
        ProcessToolKind::ExecCommand,
        services_with_gate(&fixture, Some(Arc::new(RefusingGate))),
        &fixture.definitions,
    )
    .unwrap()
    .create();
    let result = tokio::time::timeout(
        LIMIT,
        tool.invoke(
            ProcessInvocation::new(
                "gated-call",
                json!({"command": "printf ok"}).to_string(),
                fixture.templates.clone(),
            ),
            InvocationScope::new(fixture.security.clone(), (), &NeverCancelled),
        ),
    )
    .await
    .expect("gated invocation timed out")
    .unwrap();
    assert!(
        result.text.contains("blocked by test"),
        "the refusal reason reaches the model: {}",
        result.text
    );
    fixture.finish().await;
}

#[tokio::test]
async fn exec_command_runs_when_the_safety_gate_allows() {
    let fixture = Fixture::new();
    let tool = ProcessToolFactory::new(
        ProcessToolKind::ExecCommand,
        services_with_gate(&fixture, Some(Arc::new(AllowingGate))),
        &fixture.definitions,
    )
    .unwrap()
    .create();
    let result = tokio::time::timeout(
        LIMIT,
        tool.invoke(
            ProcessInvocation::new(
                "gated-call",
                json!({"command": "printf allowed"}).to_string(),
                fixture.templates.clone(),
            ),
            InvocationScope::new(fixture.security.clone(), (), &NeverCancelled),
        ),
    )
    .await
    .expect("gated invocation timed out")
    .unwrap();
    assert!(
        result.text.contains("allowed"),
        "an approving gate lets the command run: {}",
        result.text
    );
    fixture.finish().await;
}

struct OutputAssessment {
    selection: Result<parrot_domain::contracts::process_output::ProcessOutputSelection, String>,
    inputs: Mutex<
        Vec<(
            String,
            parrot_domain::contracts::process_output::ProcessOutputRegions,
        )>,
    >,
    started: Notify,
    gate: Option<Arc<ProcessLifetime>>,
}
impl parrot_domain::contracts::process_output::ProcessOutputAssessor for OutputAssessment {
    fn assess<'a>(
        &'a self,
        command: &'a str,
        regions: &'a parrot_domain::contracts::process_output::ProcessOutputRegions,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<
        'a,
        Result<
            parrot_domain::contracts::process_output::ProcessOutputSelection,
            OperationError<String>,
        >,
    > {
        Box::pin(async move {
            self.inputs
                .lock()
                .unwrap()
                .push((command.to_owned(), regions.clone()));
            self.started.notify_one();
            if let Some(gate) = &self.gate {
                tokio::select! {
                    () = gate.cancelled() => {},
                    () = cancellation.cancelled() => return Err(OperationError::Cancelled),
                }
            }
            self.selection.clone().map_err(OperationError::Failed)
        })
    }
}
struct OutputSource {
    assessor: Option<Arc<OutputAssessment>>,
}
impl parrot_domain::contracts::process_output::ProcessOutputAssessorSource for OutputSource {
    fn resolve(
        &self,
    ) -> Result<
        Option<Arc<dyn parrot_domain::contracts::process_output::ProcessOutputAssessor>>,
        String,
    > {
        Ok(self.assessor.clone().map(|value| {
            value as Arc<dyn parrot_domain::contracts::process_output::ProcessOutputAssessor>
        }))
    }
}
fn assess_output(
    fixture: &mut Fixture,
    selection: Result<parrot_domain::contracts::process_output::ProcessOutputSelection, String>,
    gate: Option<Arc<ProcessLifetime>>,
) -> Arc<OutputAssessment> {
    let assessor = Arc::new(OutputAssessment {
        selection,
        inputs: Mutex::new(Vec::new()),
        started: Notify::new(),
        gate,
    });
    Arc::get_mut(&mut fixture.services).unwrap().output_assessor = Some(Arc::new(OutputSource {
        assessor: Some(assessor.clone()),
    }));
    assessor
}
const ASSESSED_COMMAND: &str = "printf 'head-1\nhead-2\nhead-3\nhead-4\nhead-5\n'; printf 'middle-%020000d\n' 0; printf 'tail-1\ntail-2\ntail-3\ntail-4\ntail-5\n'; printf 'warning\n' >&2";

#[tokio::test]
async fn usefulness_selection_keeps_full_middle_and_blob_without_exec_cap() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let assessor = assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: false,
            middle: true,
            tail: true,
        }),
        None,
    );
    let result = fixture.exec(json!({"command": ASSESSED_COMMAND})).await;
    assert!(
        result.presentation
            == parrot_domain::contracts::tools::ToolOutputPresentation::AssessedProcessOutput
    );
    assert!(!result.text.contains("head-1"));
    assert!(result.text.contains("middle-"));
    assert!(result.text.contains("warning"));
    assert!(result.text.len() > MAX_OUTPUT_CHARACTERS);
    let inputs = assessor.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0, ASSESSED_COMMAND);
    let regions = &inputs[0].1;
    let payload = format!("{}{}{}", regions.head, regions.middle, regions.tail);
    assert!(payload.starts_with("[stdout]\nhead-1"));
    assert!(payload.ends_with("[stderr]\nwarning\n"));
    assert!(!payload.contains("Process exited"));
    let path = result
        .text
        .lines()
        .find_map(|line| {
            line.split_once(" and was saved to ")
                .map(|(_, path)| PathBuf::from(path.strip_suffix('.').unwrap()))
        })
        .unwrap();
    let blob = fs::read_to_string(path).unwrap();
    assert!(blob.contains("head-1"));
    assert!(blob.ends_with(&payload));
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_below_threshold_failure_unavailable_and_all_false() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let assessor = assess_output(&mut fixture, Err("offline".into()), None);
    let small = fixture.exec(json!({"command":"printf tiny"})).await;
    assert!(small.presentation == parrot_domain::contracts::tools::ToolOutputPresentation::Bounded);
    assert!(assessor.inputs.lock().unwrap().is_empty());
    let failed = fixture.exec(json!({"command":ASSESSED_COMMAND})).await;
    assert!(
        failed.presentation == parrot_domain::contracts::tools::ToolOutputPresentation::Bounded
    );
    assert!(failed.text.contains("Preview of saved output:"));
    assert_eq!(assessor.inputs.lock().unwrap().len(), 1);
    Arc::get_mut(&mut fixture.services).unwrap().output_assessor =
        Some(Arc::new(OutputSource { assessor: None }));
    let unavailable = fixture.exec(json!({"command":ASSESSED_COMMAND})).await;
    assert!(
        unavailable.presentation
            == parrot_domain::contracts::tools::ToolOutputPresentation::Bounded
    );
    assert!(unavailable.text.contains("Preview of saved output:"));
    Arc::get_mut(&mut fixture.services).unwrap().output_assessor = None;
    let disabled = fixture.exec(json!({"command":ASSESSED_COMMAND})).await;
    assert!(
        disabled.presentation == parrot_domain::contracts::tools::ToolOutputPresentation::Bounded
    );
    assert!(disabled.text.contains("Preview of saved output:"));
    assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: false,
            middle: false,
            tail: false,
        }),
        None,
    );
    let omitted = fixture.exec(json!({"command":ASSESSED_COMMAND})).await;
    assert!(
        omitted.presentation
            == parrot_domain::contracts::tools::ToolOutputPresentation::AssessedProcessOutput
    );
    assert!(!omitted.text.contains("middle-"));
    assert!(omitted.text.contains("omitted as not useful"));
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_dropped_waiter_delivers_once_using_owned_preparation() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let gate = Arc::new(ProcessLifetime::default());
    let assessor = assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: false,
            middle: true,
            tail: false,
        }),
        Some(gate.clone()),
    );
    let tool = fixture.tool(ProcessToolKind::ExecCommand);
    let invocation = ProcessInvocation::new(
        "drop-waiter",
        json!({"command":ASSESSED_COMMAND}).to_string(),
        fixture.templates.clone(),
    );
    let mut operation = Box::pin(tool.invoke(
        invocation,
        InvocationScope::new(fixture.security.clone(), (), &NeverCancelled),
    ));
    tokio::select! {
        _ = assessor.started.notified() => {},
        result = &mut operation => panic!("completed before assessment released: {}", result.unwrap().text),
    }
    drop(operation);
    gate.cancel();
    tokio::time::timeout(LIMIT, async {
        loop {
            if !fixture.sink.rows.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(assessor.inputs.lock().unwrap().len(), 1);
    let rows = fixture.sink.rows.lock().unwrap().clone();
    let Row::Completion(message) = &rows[0] else {
        panic!("expected completion");
    };
    assert!(message.text.contains("middle-"));
    assert!(!message.text.contains("head-1"));
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_exact_threshold_does_not_assess() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::with_configuration_and_spill_limit("", 100);
    let assessor = assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: true,
            middle: true,
            tail: true,
        }),
        None,
    );
    let exact = fixture.exec(json!({"command":"printf '%052d' 0"})).await;
    assert_eq!(exact.text.len(), 100);
    assert!(assessor.inputs.lock().unwrap().is_empty());
    let above = fixture.exec(json!({"command":"printf '%053d' 0"})).await;
    assert!(
        above.presentation
            == parrot_domain::contracts::tools::ToolOutputPresentation::AssessedProcessOutput
    );
    assert_eq!(assessor.inputs.lock().unwrap().len(), 1);
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_yielded_completion_matches_immediate_selection() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let selection = ProcessOutputSelection {
        head: false,
        middle: true,
        tail: true,
    };
    let assessor = assess_output(&mut fixture, Ok(selection), None);
    let immediate = fixture.exec(json!({"command":ASSESSED_COMMAND})).await;
    let command = format!("while [[ ! -f ready ]]; do :; done; {ASSESSED_COMMAND}");
    let yielded = fixture
        .exec(json!({"command":command,"name":"assessed-background","run_async":true}))
        .await;
    assert!(yielded.yielded_process.is_some());
    fs::write(fixture.directory.0.join("ready"), "").unwrap();
    let rows = fixture.sink.rows(1).await;
    let Row::Completion(message) = &rows[0] else {
        panic!("expected completion");
    };
    assert_eq!(
        message
            .text
            .split_once("Selected saved output:\n")
            .unwrap()
            .1,
        immediate
            .text
            .split_once("Selected saved output:\n")
            .unwrap()
            .1
    );
    let inputs = assessor.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].1, inputs[1].1);
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_cancelled_observation_does_not_repeat_assessment() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let gate = Arc::new(ProcessLifetime::default());
    let cancelled = ProcessLifetime::default();
    let assessor = assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: true,
            middle: true,
            tail: true,
        }),
        Some(gate.clone()),
    );
    let tool = fixture.tool(ProcessToolKind::ExecCommand);
    let invocation = ProcessInvocation::new(
        "cancel-waiter",
        json!({"command":ASSESSED_COMMAND}).to_string(),
        fixture.templates.clone(),
    );
    let mut operation = Box::pin(tool.invoke(
        invocation,
        InvocationScope::new(fixture.security.clone(), (), &cancelled),
    ));
    tokio::select! {
        _ = assessor.started.notified() => {},
        _ = &mut operation => panic!("completed before assessment released"),
    }
    cancelled.cancel();
    assert!(matches!(operation.await, Err(OperationError::Cancelled)));
    gate.cancel();
    let rows = fixture.sink.rows(1).await;
    assert!(matches!(&rows[0], Row::Completion(message) if message.text.contains("middle-")));
    assert_eq!(assessor.inputs.lock().unwrap().len(), 1);
    fixture.finish().await;
}

#[tokio::test]
async fn usefulness_pty_completion_assesses_only_unread_suffix() {
    use parrot_domain::contracts::process_output::ProcessOutputSelection;
    let mut fixture = Fixture::new();
    let assessor = assess_output(
        &mut fixture,
        Ok(ProcessOutputSelection {
            head: true,
            middle: true,
            tail: true,
        }),
        None,
    );
    let command = format!(
        "printf 'consumed-prefix\n'; touch prefix-ready; read -r ready; {ASSESSED_COMMAND}"
    );
    let initial = fixture
        .exec(json!({"command":command,"name":"assessed-pty","tty":true,"run_async":true}))
        .await;
    tokio::time::timeout(LIMIT, async {
        while !fixture.directory.0.join("prefix-ready").exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut consumed = initial.text;
    tokio::time::timeout(LIMIT, async {
        while !consumed.contains("consumed-prefix") {
            let prefix = fixture
                .invoke(
                    ProcessToolKind::WriteStdin,
                    json!({"name":"assessed-pty","input":"","yield_after_ms":0}),
                )
                .await;
            consumed.push_str(&prefix.text);
        }
    })
    .await
    .unwrap();
    let result = fixture
        .invoke(
            ProcessToolKind::WriteStdin,
            json!({"name":"assessed-pty","input":"go\n","yield_after_ms":10000}),
        )
        .await;
    assert!(
        result.presentation
            == parrot_domain::contracts::tools::ToolOutputPresentation::AssessedProcessOutput
    );
    assert!(result.text.contains("middle-"));
    assert!(!result.text.contains("consumed-prefix"));
    let inputs = assessor.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1);
    assert!(
        !format!(
            "{}{}{}",
            inputs[0].1.head, inputs[0].1.middle, inputs[0].1.tail
        )
        .contains("consumed-prefix")
    );
    fixture.finish().await;
}
