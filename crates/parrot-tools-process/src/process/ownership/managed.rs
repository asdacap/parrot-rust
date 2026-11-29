//! Exclusive observations and completion delivery of one stable process instance.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use parrot_domain::contracts::async_ops::{BoxFuture, Cancellation};
use parrot_domain::protocol::messages::parrot::{Delivery, InputSource};
use parrot_domain::values::identifiers::Identifier;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use super::execution::{Execution, Failure, NeverCancelled, ProcessLifetime, ProcessResult};
use super::inventory::{
    ActiveShellProcessState, ActivityKind, ShellProcessInventory, YieldedShellProcess,
};
use crate::process::execution::output::format_result_with_templates;
use parrot_foundation::template_catalog::PromptTemplateCatalog;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionMessage {
    pub message_id: String,
    pub owner_agent_session_id: String,
    pub process_name: String,
    pub text: String,
    pub activity_description: String,
    pub delivery: Delivery,
    pub input_source: InputSource,
}

/// A completion is a process-sourced steer input, not a monitor event.
pub trait CompletionSink: Send + Sync {
    fn send<'a>(
        &'a self,
        message: &'a CompletionMessage,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<()>>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessDiagnostic {
    pub operation: &'static str,
    pub outcome: &'static str,
    pub owner_agent_session_id: String,
    pub process_id: String,
    pub elapsed_milliseconds: u64,
    pub error_kind: Option<io::ErrorKind>,
}

pub trait ProcessDiagnostics: Send + Sync {
    fn write(&self, event: ProcessDiagnostic);
}

/// Reports process activity and completion without owning its execution.
pub trait ProcessReport: Send + Sync {
    fn blocks_turn(&self) -> bool;
    fn activity_kind(&self) -> ActivityKind;
    fn observe<'a>(
        &'a self,
        state: &'a ActiveShellProcessState,
        execution: Arc<dyn Execution>,
        lifetime: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<()>>;
    /// Prepares terminal output before it is consumed or delivered.
    fn prepare_result<'a>(
        &'a self,
        _: &'a str,
        result: ProcessResult,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<ProcessResult>> {
        Box::pin(async move { Ok(result) })
    }
    /// Renders a response without changing the captured process result.
    fn format_result(&self, result: &ProcessResult) -> io::Result<String> {
        Ok(result.format())
    }
    fn complete(&self, state: &ActiveShellProcessState, output: &str) -> io::Result<String>;
}

pub struct CompletionReport;
impl ProcessReport for CompletionReport {
    fn blocks_turn(&self) -> bool {
        true
    }
    fn activity_kind(&self) -> ActivityKind {
        ActivityKind::Execution
    }
    fn observe<'a>(
        &'a self,
        _: &'a ActiveShellProcessState,
        _: Arc<dyn Execution>,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn complete(&self, state: &ActiveShellProcessState, output: &str) -> io::Result<String> {
        Ok(format!(
            "Shell process '{}' completed.\n{output}",
            state.name
        ))
    }
}

#[derive(Clone, Debug)]
pub struct ShellWaitResult {
    pub name: String,
    pub running: bool,
    pub output: Vec<u16>,
    pub result: Option<ProcessResult>,
    pub yielded_process: Option<YieldedShellProcess>,
}

impl ShellWaitResult {
    pub fn format(&self, templates: &PromptTemplateCatalog) -> io::Result<String> {
        if let Some(result) = &self.result {
            return format_result_with_templates(templates, result);
        }
        let running = templates
            .render(
                "exec-command.running",
                &[("name".to_owned(), self.name.clone().into())],
                &NeverCancelled,
            )
            .map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(yielded) = &self.yielded_process
            && let (Some(stdout), Some(stderr)) = (&yielded.stdout_path, &yielded.stderr_path)
        {
            return Ok(format!(
                "{}\nProcess output is streaming at these paths.\nstdout: {}\nstderr: {}",
                running,
                stdout.display(),
                stderr.display()
            ));
        }
        let text = String::from_utf16_lossy(&self.output);
        Ok(if text.is_empty() {
            running
        } else if text.ends_with('\n') {
            format!("{text}{running}")
        } else {
            format!("{text}\n{running}")
        })
    }
}

#[derive(Default)]
struct State {
    claimed: bool,
    retired: bool,
    cursor: u64,
    completed: Option<Result<(), Failure>>,
    observation: Option<Result<(), Failure>>,
    prepared: Option<Result<(u64, ProcessResult), Failure>>,
}

#[derive(Default)]
struct Settlement {
    tasks: Vec<JoinHandle<io::Result<()>>>,
    failure: Option<Failure>,
    result: Option<Result<(), Failure>>,
}

#[derive(Default)]
struct Preparation {
    task: Option<JoinHandle<io::Result<(u64, ProcessResult)>>>,
}

pub struct ManagedShellProcess {
    pub state: ActiveShellProcessState,
    execution: Mutex<Option<Arc<dyn Execution>>>,
    inventory: Arc<ShellProcessInventory>,
    report: Arc<dyn ProcessReport>,
    sink: Arc<dyn CompletionSink>,
    diagnostics: Arc<dyn ProcessDiagnostics>,
    lifetime: Arc<ProcessLifetime>,
    visible: YieldedShellProcess,
    inner: Mutex<State>,
    changed: Notify,
    settlement: AsyncMutex<Settlement>,
    retirement: Mutex<Option<JoinHandle<io::Result<()>>>>,
    preparation: AsyncMutex<Preparation>,
}

impl ManagedShellProcess {
    pub(crate) fn start(
        state: ActiveShellProcessState,
        execution: Arc<dyn Execution>,
        inventory: Arc<ShellProcessInventory>,
        report: Arc<dyn ProcessReport>,
        sink: Arc<dyn CompletionSink>,
        diagnostics: Arc<dyn ProcessDiagnostics>,
        lifetime: Arc<ProcessLifetime>,
    ) -> io::Result<ClaimedProcess> {
        let visible = inventory.publish(state.clone()).map_err(io::Error::other)?;
        let process = Arc::new(Self {
            state,
            execution: Mutex::new(Some(execution)),
            inventory,
            report,
            sink,
            diagnostics,
            lifetime,
            visible,
            inner: Mutex::new(State {
                claimed: true,
                ..State::default()
            }),
            changed: Notify::new(),
            settlement: AsyncMutex::new(Settlement::default()),
            retirement: Mutex::new(None),
            preparation: AsyncMutex::new(Preparation::default()),
        });
        // Construction is synchronous: no caller can settle between spawning and
        // installing these handles. A dropped observation never drops a handle.
        let observe = Arc::clone(&process);
        let delivery = Arc::clone(&process);
        let tasks = vec![
            tokio::spawn(async move { observe.observe().await }),
            tokio::spawn(async move { delivery.deliver_when_unclaimed().await }),
        ];
        process
            .settlement
            .try_lock()
            .expect("new process settlement")
            .tasks = tasks;
        Ok(ClaimedProcess {
            process,
            active: true,
        })
    }

    pub fn name(&self) -> &str {
        &self.state.name
    }
    pub fn completed(&self) -> bool {
        self.inner
            .lock()
            .expect("process state")
            .completed
            .is_some()
    }
    pub fn retired(&self) -> bool {
        self.inner.lock().expect("process state").retired
    }
    pub fn blocks_turn(&self) -> bool {
        self.report.blocks_turn()
    }
    pub fn request_cancel(&self) {
        let execution = self.execution.lock().expect("process execution").clone();
        if let Some(execution) = execution {
            execution.request_cancel();
        }
    }

    fn execution(&self) -> io::Result<Arc<dyn Execution>> {
        self.execution
            .lock()
            .expect("process execution")
            .clone()
            .ok_or_else(|| delivered(self.name()))
    }

    pub fn claim(self: &Arc<Self>) -> io::Result<ClaimedProcess> {
        let mut state = self.inner.lock().expect("process state");
        if state.retired {
            return Err(delivered(self.name()));
        }
        if state.claimed {
            return Err(io::Error::other(format!(
                "Shell process '{}' is already being waited for.",
                self.name()
            )));
        }
        state.claimed = true;
        Ok(ClaimedProcess {
            process: Arc::clone(self),
            active: true,
        })
    }

    fn yielded(&self) -> YieldedShellProcess {
        let mut yielded = self.visible.clone();
        let execution = self.execution().ok();
        yielded.stdout_path = execution
            .as_ref()
            .and_then(|execution| execution.stdout_path());
        yielded.stderr_path = execution
            .as_ref()
            .and_then(|execution| execution.stderr_path());
        yielded
    }

    fn diagnostic(
        &self,
        operation: &'static str,
        outcome: &'static str,
        error: Option<&io::Error>,
    ) {
        self.diagnostics.write(ProcessDiagnostic {
            operation,
            outcome,
            owner_agent_session_id: self.state.owner_agent_session_id.clone(),
            process_id: self.state.process_id.clone(),
            elapsed_milliseconds: elapsed(self.state.started),
            error_kind: error.map(io::Error::kind),
        });
    }

    async fn observe(self: Arc<Self>) -> io::Result<()> {
        let execution = self.execution()?;
        let completion = async {
            let result = tokio::select! {
                result = execution.wait() => result,
                () = self.lifetime.cancelled() => {
                    execution.request_cancel();
                    execution.wait().await
                }
            };
            let duration = result
                .as_ref()
                .ok()
                .map(|result| result.elapsed_milliseconds);
            match &result {
                Ok(result) => self.diagnostic(
                    "completed",
                    if result.exit_code == 0 {
                        "succeeded"
                    } else {
                        "failed"
                    },
                    None,
                ),
                Err(error) => self.diagnostic(
                    "completed",
                    if error.kind() == io::ErrorKind::Interrupted {
                        "cancelled"
                    } else {
                        "failed"
                    },
                    Some(error),
                ),
            }
            self.inventory.complete(&self.state.process_id, duration);
            self.inner.lock().expect("process state").completed =
                Some(result.map(|_| ()).map_err(|error| Failure::capture(&error)));
            self.changed.notify_waiters();
        };
        let observation = async {
            let result = self
                .report
                .observe(&self.state, Arc::clone(&execution), self.lifetime.as_ref())
                .await;
            self.inner.lock().expect("process state").observation =
                Some(result.as_ref().map(|_| ()).map_err(Failure::capture));
            self.changed.notify_waiters();
            result
        };
        let ((), observed) = tokio::join!(completion, observation);
        observed
    }

    async fn changed_until(&self, predicate: impl Fn(&State) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if predicate(&self.inner.lock().expect("process state")) {
                return;
            }
            changed.await;
        }
    }

    fn release_claim(&self) {
        let mut state = self.inner.lock().expect("process state");
        if state.claimed && !state.retired {
            state.claimed = false;
            drop(state);
            self.changed.notify_waiters();
        }
    }

    fn retire_locked(&self, state: &mut State) {
        if state.retired {
            return;
        }
        state.prepared = None;
        state.retired = true;
        state.claimed = false;
        let mut retained = self.execution.lock().expect("process execution");
        if let Some(execution) = retained.as_ref().cloned() {
            if execution.stdout_path().is_some() {
                // Pipe output lives in its files: retired history must not keep
                // the execution's cached strings or native resources alive.
                retained.take();
            }
            let retirement = tokio::spawn(async move { execution.settle().await });
            *self.retirement.lock().expect("process retirement") = Some(retirement);
        }
        self.changed.notify_waiters();
    }

    async fn prepare_completed(&self) -> io::Result<(u64, ProcessResult)> {
        let mut preparation = self.preparation.lock().await;
        {
            let state = self.inner.lock().expect("process state");
            if state.retired {
                return Err(delivered(self.name()));
            }
            if let Some(result) = &state.prepared {
                return result.as_ref().cloned().map_err(Failure::error);
            }
        }
        if preparation.task.is_none() {
            let cursor = self.inner.lock().expect("process state").cursor;
            let (cursor, result) = self.execution()?.read_result(cursor)?;
            let report = self.report.clone();
            let command = self.state.command.clone();
            let lifetime = self.lifetime.clone();
            preparation.task = Some(tokio::spawn(async move {
                let result = report
                    .prepare_result(&command, result, lifetime.as_ref())
                    .await?;
                Ok((cursor, result))
            }));
        }
        let task = preparation.task.as_mut().expect("retained preparation");
        let result = match task.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(error.to_string())),
        };
        preparation.task = None;
        let mut state = self.inner.lock().expect("process state");
        state.prepared = Some(result.map_err(|error| Failure::capture(&error)));
        state
            .prepared
            .as_ref()
            .expect("prepared output")
            .as_ref()
            .cloned()
            .map_err(Failure::error)
    }

    async fn commit_completed(
        &self,
        cancellation: &dyn Cancellation,
    ) -> io::Result<ShellWaitResult> {
        {
            let mut state = self.inner.lock().expect("process state");
            if state.retired {
                return Err(delivered(self.name()));
            }
            if let Some(Err(error)) = &state.completed {
                let error = error.error();
                self.retire_locked(&mut state);
                return Err(error);
            }
        }
        let prepared = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = self.prepare_completed() => result,
        };
        let mut state = self.inner.lock().expect("process state");
        match prepared {
            Ok((cursor, result)) => {
                state.cursor = cursor;
                self.retire_locked(&mut state);
                Ok(ShellWaitResult {
                    name: self.name().into(),
                    running: false,
                    output: Vec::new(),
                    result: Some(result),
                    yielded_process: None,
                })
            }
            Err(error) => {
                self.retire_locked(&mut state);
                Err(error)
            }
        }
    }

    async fn commit_running(&self, cancellation: &dyn Cancellation) -> io::Result<ShellWaitResult> {
        let running = {
            let mut state = self.inner.lock().expect("process state");
            if state.completed.is_some() {
                None
            } else {
                let (cursor, output) = self.execution()?.read_transcript(state.cursor)?;
                let yielded = self.yielded();
                state.cursor = cursor;
                state.claimed = false;
                Some(ShellWaitResult {
                    name: self.name().into(),
                    running: true,
                    output,
                    result: None,
                    yielded_process: Some(yielded),
                })
            }
        };
        if let Some(result) = running {
            self.changed.notify_waiters();
            self.diagnostic("yield", "running", None);
            Ok(result)
        } else {
            self.commit_completed(cancellation).await
        }
    }

    async fn deliver_when_unclaimed(self: Arc<Self>) -> io::Result<()> {
        self.changed_until(|state| state.completed.is_some()).await;
        let failed = {
            let state = self.inner.lock().expect("process state");
            match state.completed.as_ref().expect("completed") {
                Ok(_) => None,
                Err(error) if error.kind == io::ErrorKind::Interrupted => return Ok(()),
                Err(error) => Some(format!("error: {}", error.message)),
            }
        };
        self.changed_until(|state| state.observation.is_some())
            .await;
        {
            let mut state = self.inner.lock().expect("process state");
            if let Some(Err(error)) = &state.observation {
                let error = error.error();
                self.retire_locked(&mut state);
                return Err(error);
            }
        }
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.inner.lock().expect("process state");
                if state.retired {
                    return Ok(());
                }
                if !state.claimed {
                    state.claimed = true;
                    break;
                }
            }
            tokio::select! {
                () = changed => {},
                () = self.lifetime.cancelled() => return Ok(()),
            }
        }
        let mut speculative: Option<(u64, u64, ProcessResult)> = None;
        let delivery = async {
            let output = if let Some(error) = failed {
                error
            } else {
                let start_cursor = self.inner.lock().expect("process state").cursor;
                let (cursor, result) = self.prepare_completed().await?;
                let output = self.report.format_result(&result)?;
                speculative = Some((start_cursor, cursor, result));
                output
            };
            let text = self.report.complete(&self.state, &output)?;
            let message = CompletionMessage {
                message_id: Identifier::message_id()?,
                owner_agent_session_id: self.state.owner_agent_session_id.clone(),
                process_name: self.name().into(),
                text,
                activity_description: format!("process {} completion", self.name()),
                delivery: Delivery::DELIVERY_STEER,
                input_source: InputSource::INPUT_SOURCE_PROCESS,
            };
            if self
                .sink
                .send(&message, self.lifetime.as_ref())
                .await
                .is_err()
            {
                self.sink.send(&message, &NeverCancelled).await?;
            }
            let mut state = self.inner.lock().expect("process state");
            if let Some((start, cursor, _)) = &speculative {
                if state.cursor != *start {
                    return Err(io::Error::other(format!(
                        "Shell process '{}' output was consumed concurrently.",
                        self.name()
                    )));
                }
                state.cursor = *cursor;
            }
            self.retire_locked(&mut state);
            Ok(())
        }
        .await;
        if let Err(error) = &delivery {
            if let Some((start, _, result)) = speculative
                && start > 0
                && let Some(path) = result.blob_path
            {
                let _ = std::fs::remove_file(path);
            }
            if error.kind() == io::ErrorKind::Interrupted && self.lifetime.is_cancelled() {
                self.release_claim();
            } else {
                self.diagnostic("delivery", "failed", Some(error));
                let mut state = self.inner.lock().expect("process state");
                self.retire_locked(&mut state);
            }
        }
        // The source report loop records terminal delivery failures and retires
        // the process; those handled failures do not fail owner settlement.
        Ok(())
    }

    /// All handles stay stored while awaited, including if an observer drops this future.
    pub async fn settle(&self) -> io::Result<()> {
        let mut settlement = self.settlement.lock().await;
        if let Some(result) = &settlement.result {
            return result.as_ref().map(|_| ()).map_err(Failure::error);
        }
        while let Some(task) = settlement.tasks.last_mut() {
            if let Err(error) = join(task).await {
                settlement
                    .failure
                    .get_or_insert_with(|| Failure::capture(&error));
            }
            settlement.tasks.pop();
        }
        // Both drivers have finished creating retirement work. Keep its handle
        // stored before awaiting so a dropped settle observer cannot detach it.
        if let Some(retirement) = self.retirement.lock().expect("process retirement").take() {
            settlement.tasks.push(retirement);
        }
        while let Some(task) = settlement.tasks.last_mut() {
            if let Err(error) = join(task).await {
                settlement
                    .failure
                    .get_or_insert_with(|| Failure::capture(&error));
            }
            settlement.tasks.pop();
        }
        {
            let mut preparation = self.preparation.lock().await;
            if let Some(task) = preparation.task.as_mut() {
                let result = match task.await {
                    Ok(result) => result,
                    Err(error) => Err(io::Error::other(error.to_string())),
                };
                preparation.task = None;
                let mut state = self.inner.lock().expect("process state");
                if !state.retired {
                    state.prepared = Some(result.map_err(|error| Failure::capture(&error)));
                }
            }
        }
        let execution = self.execution.lock().expect("process execution").clone();
        if let Some(execution) = execution
            && let Err(error) = execution.settle().await
        {
            settlement
                .failure
                .get_or_insert_with(|| Failure::capture(&error));
        }
        let result = settlement
            .failure
            .as_ref()
            .map_or(Ok(()), |error| Err(error.error()));
        settlement.result = Some(result.as_ref().map(|_| ()).map_err(Failure::capture));
        result
    }
}

/// A claim belongs to this instance, never a fresh lookup of its reusable name.
pub struct ClaimedProcess {
    process: Arc<ManagedShellProcess>,
    active: bool,
}
impl ClaimedProcess {
    pub fn process(&self) -> &Arc<ManagedShellProcess> {
        &self.process
    }
    pub fn yield_now(mut self) -> YieldedShellProcess {
        let visible = self.process.yielded();
        self.process.release_claim();
        self.active = false;
        visible
    }
    /// Waits for completion up to the optional timeout. A fired steer future
    /// yields the running process early, exactly like an elapsed timeout.
    pub async fn wait<'s>(
        mut self,
        yield_after: Option<Duration>,
        steer: BoxFuture<'s, ()>,
        cancellation: &dyn Cancellation,
    ) -> io::Result<ShellWaitResult> {
        cancellation.check().map_err(|_| cancelled())?;
        let completion = self
            .process
            .changed_until(|state| state.completed.is_some());
        let completed = if let Some(delay) = yield_after {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(cancelled()),
                () = completion => true,
                () = steer => false,
                () = tokio::time::sleep(delay) => false,
            }
        } else {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(cancelled()),
                () = completion => true,
            }
        };
        let result = if completed {
            self.process.commit_completed(cancellation).await
        } else {
            self.process.commit_running(cancellation).await
        };
        if matches!(&result, Err(error) if error.kind() == io::ErrorKind::Interrupted && cancellation.is_cancelled())
        {
            return result;
        }
        if result.is_err() {
            let mut state = self.process.inner.lock().expect("process state");
            self.process.retire_locked(&mut state);
        }
        self.active = false;
        result
    }
    pub async fn write_stdin(
        self,
        input: &str,
        yield_after: Duration,
        cancellation: &dyn Cancellation,
    ) -> io::Result<ShellWaitResult> {
        cancellation.check().map_err(|_| cancelled())?;
        let execution = self.process.execution()?;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = execution.write_stdin(input) => result?,
        }
        self.wait(
            Some(yield_after),
            Box::pin(std::future::pending()),
            cancellation,
        )
        .await
    }
    pub fn send_signal(self, signal: i32, cancellation: &dyn Cancellation) -> io::Result<()> {
        let result = cancellation
            .check()
            .map_err(|_| cancelled())
            .and_then(|()| self.process.execution()?.send_signal(signal));
        let outcome = match &result {
            Ok(()) => "sent",
            Err(error) if error.kind() == io::ErrorKind::Interrupted => "cancelled",
            Err(_) => "failed",
        };
        self.process
            .diagnostic("signal", outcome, result.as_ref().err());
        result
    }
}
impl Drop for ClaimedProcess {
    fn drop(&mut self) {
        if self.active {
            self.process.release_claim();
        }
    }
}

fn delivered(name: &str) -> io::Error {
    io::Error::other(format!(
        "Shell process '{name}' has already been delivered."
    ))
}
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "operation cancelled")
}
fn elapsed(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}
async fn join(task: &mut JoinHandle<io::Result<()>>) -> io::Result<()> {
    task.await.map_err(io::Error::other)?
}
