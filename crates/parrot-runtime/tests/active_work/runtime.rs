//! T52 through the actual retained scopes, RuntimeBackend, SQLite/JSONL and wait registration.
//! The synthetic process observer is a domain port, not production OS-adapter proof.
use super::support;

use parrot_domain::{
    contracts::{
        async_ops::{BoxFuture, Cancellation, OperationError},
        events::EventPublisher,
        interactions::AgentAskReply,
        status::{
            ActiveWorkObservation, ActiveWorkState, ProcessStatusSnapshot, ProcessStatusSource,
        },
        storage::Committed,
    },
    protocol::messages::parrot::{self as protocol, Event},
    values::{
        accounting::RetainedAgentBudget,
        agent_tasks::{ExecutionStatus as TaskState, Task, TaskPayload},
    },
};
use parrot_foundation::clock::SystemClock;
use parrot_provider::sessions;
use parrot_runtime::filtering::ReasoningSkipFilter;
use parrot_runtime::{
    active_work::{
        blockers::{
            ActiveWorkBlocker, ActiveWorkReminder, ChildBlocker, ProcessBlocker, TaskBlocker,
            TaskSnapshotSource,
        },
        completion::SessionCompletion,
        exit_reminders::ExitReminders,
        wait::{WaitDuration, WaitService},
    },
    agent_turn::{
        engine::{Publisher, RuntimeBackend, RuntimeConfig},
        lifecycle::{
            AgentSession, DrainState, Execution, ExecutionStatus, IncomingActivity, Signal,
        },
        provider_call::ProviderActivity,
        services::*,
    },
    children::*,
    event_broker::{BrokerError, EventBroker},
    interactions::*,
    prompt_assembly::{PromptResult, SystemPrompt},
};
use parrot_storage::{
    conversation::{AgentHistoryView, MessageRole},
    events::{ConversationPart, NeverCancelled},
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};
use support::{Gate, Histories, Scripted, Security, Tools, bounded, id, templates};

struct Prompt;
impl SystemPrompt for Prompt {
    fn renew_epoch(&mut self) {}
    fn sample_epoch<'a>(&'a mut self, _: &'a dyn Cancellation) -> BoxFuture<'a, PromptResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn read_system_prompts(
        &mut self,
        _: &parrot_provider::routing::aliases::ResolvedModelSelection,
    ) -> PromptResult<Vec<(String, String)>> {
        Ok(vec![(
            "test:instructions".into(),
            "offline T52 fixture".into(),
        )])
    }
}
struct Skills;
impl TurnSkills for Skills {
    fn begin_turn<'a>(&'a self, _: &'a dyn Cancellation) -> BoxFuture<'a, PromptResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn get_skills<'a>(
        &'a self,
        references: &'a [parrot_core::SkillReference],
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, PromptResult<Vec<Option<parrot_core::Skill>>>> {
        Box::pin(async move { Ok(references.iter().map(|_| None).collect()) })
    }
    fn read_skill_content<'a>(
        &'a self,
        _: &'a parrot_core::Skill,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, PromptResult<parrot_core::SkillContent>> {
        Box::pin(async { panic!("empty skill store has no content") })
    }
    fn end_turn(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
struct Status;
impl TurnStatus<Security> for Status {
    fn factory(&self) -> Arc<parrot_runtime::active_work::status::StatusProvidersFactory> {
        let environment = std::collections::BTreeMap::from([
            ("HOME".to_owned(), "/tmp/t47/home".to_owned()),
            ("XDG_CONFIG_HOME".to_owned(), "/tmp/t47/config".to_owned()),
            ("XDG_STATE_HOME".to_owned(), "/tmp/t47/state".to_owned()),
            ("XDG_DATA_HOME".to_owned(), "/tmp/t47/data".to_owned()),
            ("WORKDIR".to_owned(), "/tmp/t47/work".to_owned()),
        ]);
        Arc::new(
            parrot_runtime::active_work::status::StatusProvidersFactory::new(
                Arc::new(
                    parrot_foundation::template_catalog::PromptTemplateCatalog::from_content(
                        "",
                        &environment,
                    )
                    .unwrap()
                    .1,
                ),
                vec![],
                vec![],
                vec![],
            )
            .unwrap(),
        )
    }
    fn bind_identity(
        &self,
        _: &TurnSelection<Security>,
    ) -> (
        parrot_runtime::active_work::status::StatusQuery,
        parrot_runtime::plan_mode::ModeResult<String>,
    ) {
        (
            parrot_runtime::active_work::status::StatusQuery {
                session_id: String::new(),
                parent_session_id: String::new(),
                parent_session_name: String::new(),
                profile: "test".into(),
                requested_model: String::new(),
            },
            Ok(String::new()),
        )
    }
}
struct Activity;
impl ProviderActivity for Activity {
    fn begin_provider_request(&self) {}
    fn observe_provider_event(&self, _: &sessions::Event) {}
    fn finish_provider_request(&self) {}
}
impl SessionActivity for Activity {
    fn change_state(&self, _: DrainState) {}
    fn begin_execution(&self) -> i64 {
        1
    }
    fn execution_duration(&self) -> Duration {
        Duration::ZERO
    }
    fn finish_execution(&self, _: i64, _: &Execution) {}
    fn turn_started(&self) {}
    fn turn_finished(&self, _: &str, _: Option<&str>) {}
    fn assistant_message(&self, _: &str) {}
}
struct NoParent;
impl ParentCompletion for NoParent {
    fn deliver_correlated<'a>(
        &'a self,
        execution: &'a parrot_runtime::agent_turn::lifecycle::Execution,
        elapsed_ms: Option<i64>,
        _: &'a str,
    ) -> parrot_domain::contracts::async_ops::BoxFuture<
        'a,
        Result<(), parrot_runtime::agent_turn::services::TurnError>,
    > {
        self.deliver(execution, elapsed_ms)
    }

    fn deliver<'a>(
        &'a self,
        _: &'a Execution,
        _: Option<i64>,
    ) -> BoxFuture<'a, Result<(), TurnError>> {
        Box::pin(async { Ok(()) })
    }
}
#[derive(Default)]
struct Tasks {
    values: Mutex<Vec<Task>>,
    observations: AtomicUsize,
}
impl TaskSnapshotSource for Tasks {
    fn snapshot(&self) -> BoxFuture<'_, Vec<Task>> {
        Box::pin(async {
            self.observations.fetch_add(1, Ordering::SeqCst);
            self.values.lock().unwrap().clone()
        })
    }
}
#[derive(Default)]
struct Processes(Mutex<Vec<ActiveWorkObservation>>);
impl ProcessStatusSource for Processes {
    fn active(&self) -> Vec<ActiveWorkObservation> {
        self.0.lock().unwrap().clone()
    }
    fn snapshot(&self) -> Vec<ProcessStatusSnapshot> {
        vec![]
    }
}
#[derive(Default)]
struct AskDelivery(AtomicUsize);
impl AgentAskDelivery for AskDelivery {
    fn steer<'a>(
        &'a self,
        _: &'a PendingAgentAsk,
        _: String,
        _: String,
    ) -> BoxFuture<'a, Result<(), InteractionError>> {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
struct AskTemplates;
impl AgentAskTemplates for AskTemplates {
    fn ask(&self, request: &PendingAgentAsk) -> Result<String, InteractionError> {
        Ok(format!(
            "{} ({}): {}",
            request.asker.name, request.id, request.message
        ))
    }
    fn reminder(&self, requests: &[PendingAgentAsk]) -> Result<String, InteractionError> {
        let mut names = requests
            .iter()
            .map(|request| request.asker.name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        Ok(format!(
            "Pending asks:\n- {}\nReply before finishing.",
            names.join("\n- ")
        ))
    }
    fn timeout(&self, request: &PendingAgentAsk) -> Result<String, InteractionError> {
        Ok(format!("{} timed out", request.id))
    }
}
#[derive(Default)]
struct CallbackBinding {
    source: Mutex<Option<Arc<dyn CompletionStateSource>>>,
    close_after_observation: Mutex<Option<parrot_storage::database::SessionDatabase>>,
}
impl CompletionStateSource for CallbackBinding {
    fn get_pending_ask_reminder<'a>(
        &'a self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<Option<String>, TurnError>> {
        Box::pin(async move {
            let source = self
                .source
                .lock()
                .unwrap()
                .clone()
                .expect("fixture completion source must bind before admission");
            source.get_pending_ask_reminder(cancellation).await
        })
    }
    fn get_active_work_reminder<'a>(
        &'a self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<Option<String>, TurnError>> {
        Box::pin(async move {
            let source = self
                .source
                .lock()
                .unwrap()
                .clone()
                .expect("fixture completion source must bind before admission");
            source.get_active_work_reminder(cancellation).await
        })
    }
    fn get_exit_reminder<'a>(
        &'a self,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<Option<String>, TurnError>> {
        Box::pin(async move {
            let source = self
                .source
                .lock()
                .unwrap()
                .clone()
                .expect("fixture completion source must bind before admission");
            let reminder = source.get_exit_reminder(cancellation).await?;
            let database = self.close_after_observation.lock().unwrap().take();
            if let Some(database) = database {
                database.close().await.unwrap();
            }
            Ok(reminder)
        })
    }
    fn get_task_leaf_reminder<'a>(
        &'a self,
        candidate: &'a str,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<Option<String>, TurnError>> {
        Box::pin(async move {
            let source = self
                .source
                .lock()
                .unwrap()
                .clone()
                .expect("fixture completion source must bind before admission");
            source.get_task_leaf_reminder(candidate, cancellation).await
        })
    }
}
type Backend = RuntimeBackend<Security>;
struct Built {
    identity: Arc<AgentIdentity>,
    session: AgentSession<Backend>,
    provider: Scripted,
    history: AgentHistoryView,
    broker: Arc<EventBroker>,
    callback: Arc<CallbackBinding>,
    active: Mutex<Option<Arc<ActiveWorkReminder>>>,
    tasks: Arc<Tasks>,
    processes: Arc<Processes>,
    asks: Arc<AgentAsks>,
    delivery: Arc<AskDelivery>,
}
impl Built {
    fn gates(&self, count: usize) -> Vec<Arc<Gate>> {
        let gates = (0..count).map(|_| Gate::new()).collect::<Vec<_>>();
        self.provider
            .gates
            .lock()
            .unwrap()
            .extend(gates.iter().cloned());
        gates
    }
    fn wait_service(&self) -> WaitService<Backend> {
        WaitService {
            session: self.session.clone(),
            active_work: self.active.lock().unwrap().clone().unwrap(),
        }
    }
    async fn send(&self, text: &str) -> parrot_runtime::agent_turn::lifecycle::SendResult {
        bounded(self.session.send(
            vec![ConversationPart::text(text)],
            id(),
            protocol::Delivery::DELIVERY_STEER,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        ))
        .await
        .unwrap()
    }
    async fn events(&self) -> Vec<Event> {
        self.history
            .repository()
            .events()
            .replay()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.agent_session_id == self.history.agent_session_id())
            .collect()
    }
    async fn endings(&self) -> usize {
        self.events()
            .await
            .iter()
            .filter(|event| event.has_turn_ended())
            .count()
    }
    fn active_work(&self) -> Arc<ActiveWorkReminder> {
        self.active.lock().unwrap().clone().unwrap()
    }
}
struct Factory {
    histories: Arc<Histories>,
    ask_broker: Arc<AgentAskBroker>,
    built: Mutex<BTreeMap<String, Arc<Built>>>,
    providers: Mutex<BTreeMap<String, Scripted>>,
    publication_failure: Mutex<Option<bool>>,
    publication_attempts: Arc<AtomicUsize>,
}
impl Factory {
    fn get(&self, name: &str) -> Arc<Built> {
        self.built.lock().unwrap().get(name).unwrap().clone()
    }
    fn bind(&self, scope: &Arc<Scope<Security>>) {
        let built = self.get(&scope.identity().session.name);
        let active = Arc::new(ActiveWorkReminder {
            blockers: vec![
                Arc::new(ChildBlocker {
                    children: scope.children().clone(),
                    owner_session_id: scope.identity().session.session_id.clone(),
                }),
                Arc::new(ProcessBlocker {
                    processes: built.processes.clone(),
                }),
                Arc::new(TaskBlocker {
                    tasks: built.tasks.clone(),
                    templates: templates(),
                }),
            ],
            templates: templates(),
        });
        *built.active.lock().unwrap() = Some(active.clone());
        *built.callback.source.lock().unwrap() = Some(Arc::new(SessionCompletion {
            asks: Some(built.asks.clone()),
            active_work: active,
            reminders: built.session.backend().reminders().clone(),
        }));
    }
}
impl ScopeFactory<Security> for Factory {
    fn create(
        &self,
        prepared: PreparedScope<Security>,
    ) -> BoxFuture<'_, ChildResult<ScopeParts<Security>>> {
        Box::pin(async move {
            let identity = prepared.identity.clone();
            let history = prepared.history.clone();
            let broker = Arc::new(EventBroker::new());
            let publisher: Arc<Publisher> = match *self.publication_failure.lock().unwrap() {
                Some(cancel) => Arc::new(RejectPublication {
                    history: history.clone(),
                    broker: broker.clone(),
                    cancel,
                    attempts: self.publication_attempts.clone(),
                }),
                None => broker.clone(),
            };
            let reminders = Arc::new(
                ExitReminders::new(history.clone(), publisher.clone(), templates())
                    .await
                    .unwrap(),
            );
            let callback = Arc::new(CallbackBinding::default());
            let delivery = Arc::new(AskDelivery::default());
            let asks = Arc::new(
                self.ask_broker
                    .register(
                        AgentAskIdentity {
                            session_id: identity.session.session_id.clone(),
                            name: identity.session.name.clone(),
                        },
                        delivery.clone(),
                        Arc::new(AskTemplates),
                    )
                    .unwrap(),
            );
            let ancestor_ids = {
                let built = self.built.lock().unwrap();
                let mut parent = identity.session.parent_session_id.clone();
                let mut ancestors = Vec::new();
                while !parent.is_empty() {
                    let ancestor = built
                        .values()
                        .find(|entry| entry.identity.session.session_id == parent)
                        .unwrap();
                    ancestors.push(parent);
                    parent = ancestor.identity.session.parent_session_id.clone();
                }
                ancestors
            };
            let statistics = history
                .repository()
                .events()
                .get_runtime_statistics()
                .await
                .unwrap();
            let ancestors = ancestor_ids
                .into_iter()
                .map(|id| {
                    let statistics = statistics.get_agent_statistics(&id);
                    (id, statistics)
                })
                .collect();
            let store = crate::agent_state_support::test_agent_state_store(
                &self
                    .histories
                    .path
                    .join("agent-state")
                    .join(identity.session.name.clone()),
                &identity.session.name,
            )
            .await;
            let runtime_config = RuntimeConfig {
                agent_state: store.clone(),
                tool_execution: crate::tool_execution_support::tool_execution_config(
                    &history,
                    templates(),
                    publisher.clone(),
                ),
                agent_limits: parrot_foundation::config::runtime::AgentLimitsConfig::default(),
                identity: identity.session.clone(),
                history: history.clone(),
                broker: broker.clone(),
                publisher,
                selection: prepared.selection.clone(),
                tools: Arc::new(Tools::default()),
                prompt: Box::new(Prompt),
                skills: Arc::new(Skills),
                context: self.histories.controller(history.clone()),
                filter: Arc::new(ReasoningSkipFilter::new(&Default::default())),
                filter_settings: disabled_filter_settings(),
                status: Arc::new(Status),
                completion_sources: vec![callback.clone()],
                templates: templates(),
                reminders,
                output: Arc::new(support::Output::default()),
                activity: Arc::new(Activity),
                parent_completion: prepared.parent_completion,
                ancestors,
                event_id: Arc::new(id),
                stall_steps: 2,
            };
            let backend = RuntimeBackend::with_sessions(
                runtime_config,
                parrot_provider::sessions::ProviderSessions::new(),
            )
            .await
            .map_err(|error| ChildError::failure("runtime", error.to_string()))?;
            let session = AgentSession::with_state(backend, prepared.lifetime, store);
            let provider = self
                .providers
                .lock()
                .unwrap()
                .remove(&identity.session.name)
                .unwrap();
            let built = Arc::new(Built {
                identity: identity.clone(),
                session: session.clone(),
                provider,
                history,
                broker,
                callback,
                active: Mutex::new(None),
                tasks: Arc::new(Tasks::default()),
                processes: Arc::new(Processes::default()),
                asks,
                delivery,
            });
            let adapter = Arc::new(SessionAdapter::new(
                identity.clone(),
                prepared.selection,
                session,
            ));
            self.built
                .lock()
                .unwrap()
                .insert(identity.session.name.clone(), built);
            Ok(ScopeParts {
                agent_state: prepared.agent_state.clone(),
                session: adapter,
                services: vec![],
                publishers: vec![],
                work: vec![],
                resources: vec![],
                final_resources: vec![],
            })
        })
    }
}
struct Harness {
    histories: Arc<Histories>,
    factory: Arc<Factory>,
    registry: Arc<AgentRegistry<Security>>,
}
impl Harness {
    fn new() -> Self {
        let histories = Histories::new();
        let factory = Arc::new(Factory {
            histories: histories.clone(),
            ask_broker: Arc::new(AgentAskBroker::new(
                Duration::from_secs(300),
                Arc::new(SystemClock),
            )),
            built: Mutex::new(BTreeMap::new()),
            providers: Mutex::new(BTreeMap::new()),
            publication_failure: Mutex::new(None),
            publication_attempts: Arc::new(AtomicUsize::new(0)),
        });
        let registry = AgentRegistry::new(RegistryConfig {
            agent_limits: parrot_foundation::config::runtime::AgentLimitsConfig {
                disable_recursion_limit: false,
            },
            profiles: Arc::new(support::Profiles),
            factory: factory.clone(),
            histories: histories.clone(),
            states: Arc::new(AgentStateFiles::new(
                histories
                    .repository
                    .events()
                    .database()
                    .selected_root()
                    .clone(),
            )),
            router: Scripted::default().router(),
            ids: Arc::new(support::Ids),
            diagnostics: Arc::new(support::Diagnostics::default()),
            retained: RetainedAgentBudget::new(32),
            lifetime: Arc::new(Signal::new()),
            validate_child: Arc::new(|_| Ok(())),
        });
        Self {
            histories,
            factory,
            registry,
        }
    }
    async fn scope(
        &self,
        parent: Option<&Arc<Scope<Security>>>,
        name: &str,
    ) -> Arc<Scope<Security>> {
        self.scope_with_delivery(parent, name, CompletionDelivery::RetainedOnly)
            .await
    }
    async fn scope_with_delivery(
        &self,
        parent: Option<&Arc<Scope<Security>>>,
        name: &str,
        delivery: CompletionDelivery,
    ) -> Arc<Scope<Security>> {
        let identity = if let Some(parent) = parent {
            let mut name_path = parent.identity().name_path.clone();
            name_path.push(name.into());
            Arc::new(AgentIdentity {
                session: SessionIdentity {
                    session_id: id(),
                    name: name.into(),
                    parent_session_id: parent.identity().session.session_id.clone(),
                    depth: parent.identity().session.depth + 1,
                },
                parent_name: parent.identity().session.name.clone(),
                name_path,
                prompt_scope: parent.identity().prompt_scope.derive_child(
                    name,
                    parent.identity().session.depth + 1,
                    "T52 fixture",
                ),
                templates: templates(),
            })
        } else {
            AgentIdentity::root(id(), name.into(), templates())
        };
        let provider = Scripted::default();
        let lineage = PolicyLineage::root();
        let selection = Arc::new(SelectionCell::new(
            support::selection(&provider, "first", "build", 0xff),
            lineage.clone(),
        ));
        let history = self.histories.history(&identity);
        self.factory
            .providers
            .lock()
            .unwrap()
            .insert(name.into(), provider);
        let local_scope = if parent.is_some() { "T52 fixture" } else { "" };
        let agent_state = self
            .registry
            .prepare_state(
                &identity,
                &selection.current().unwrap(),
                local_scope,
                delivery,
            )
            .await
            .unwrap();
        let parts = self
            .factory
            .create(PreparedScope {
                agent_state: agent_state.clone(),
                identity: identity.clone(),
                history: history.clone(),
                selection: selection.clone(),
                lineage,
                parent_completion: if delivery == CompletionDelivery::Automatic {
                    ParentScope::completion(
                        identity.clone(),
                        parent,
                        delivery,
                        Arc::new(support::Ids),
                    )
                } else {
                    Arc::new(NoParent)
                },
                lifetime: self.registry.lifetime(),
            })
            .await
            .unwrap();
        let scope = bounded(
            Scope::create(ScopeConfig {
                authority: self.registry.clone(),
                identity,
                history,
                selection,
                parent: parent.cloned(),
                delivery,
                retention: None,
                parts,
            })
            .join(),
        )
        .await
        .unwrap();
        self.factory.bind(&scope);
        if let Some(parent) = parent {
            assert!(parent.children().try_add(scope.clone()).unwrap());
        } else {
            self.registry.register_root(scope.clone()).unwrap();
        }
        scope
    }
    async fn close(&self) {
        bounded(self.registry.shutdown().join()).await.unwrap();
    }
}

fn task(state: TaskState) -> Task {
    Task {
        name: "hidden-owned".into(),
        dependencies: vec![],
        description: "Resolve owned work".into(),
        payload: TaskPayload::Instruction("work".into()),
        acceptance_criteria: "done".into(),
        model: None,
        hidden: true,
        state,
        result: None,
        failure: None,
    }
}
async fn assert_pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
    assert!(std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await);
}

#[tokio::test]
async fn failed_child_turn_failed_append_does_not_leave_a_completion_blocker() {
    let h = Harness::new();
    let parent = h.scope(None, "root").await;
    let child_scope = h.scope(Some(&parent), "worker").await;
    let child = h.factory.get("worker");
    let gate = child.gates(1).remove(0);
    child
        .provider
        .failures
        .lock()
        .unwrap()
        .push_back(sessions::Error::Provider(
            "child-provider-failure-marker".into(),
        ));
    h.histories.repository.events().transaction(|tx| {
        tx.execute_batch("CREATE TRIGGER reject_child_turn_failed BEFORE INSERT ON event WHEN instr(NEW.payload, 'child-provider-failure-marker') > 0 BEGIN SELECT RAISE(ABORT, 'rejected TurnFailed append'); END;")?;
        Ok(())
    }).await.unwrap();
    let done = child
        .session
        .enqueue_execution(
            vec![ConversationPart::text("child work")],
            id(),
            None,
            None,
            Arc::new(NeverCancelled),
        )
        .unwrap();
    gate.entered().await;
    let blocker = ChildBlocker {
        children: parent.children().clone(),
        owner_session_id: parent.identity().session.session_id.clone(),
    };
    assert!(blocker.observe().await.unwrap().is_some());
    gate.open();
    assert_eq!(
        bounded(done.join()).await.unwrap().status,
        ExecutionStatus::Failed
    );
    let events = child.events().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.has_turn_started())
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.has_turn_failed())
            .count(),
        0
    );
    assert!(!child_scope.session().is_active());
    assert_eq!(blocker.observe().await.unwrap(), None);
    let root = h.factory.get("root");
    let gate = root.gates(1).remove(0);
    let sent = root.send("finish").await;
    gate.entered().await;
    gate.open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.endings().await, 1);
    h.close().await;
}

#[tokio::test]
async fn active_direct_child_blocks_until_real_child_execution_settles() {
    let h = Harness::new();
    let parent = h.scope(None, "root").await;
    let child_scope = h.scope(Some(&parent), "worker").await;
    let child = h.factory.get("worker");
    let child_gate = child.gates(1).remove(0);
    let child_sent = child.send("child work").await;
    child_gate.entered().await;
    let root = h.factory.get("root");
    let gates = root.gates(2);
    let sent = root.send("finish").await;
    gates[0].entered().await;
    gates[0].open();
    gates[1].entered().await;
    assert_eq!(root.endings().await, 0);
    assert!(
        root.provider.requests.lock().unwrap()[1]
            .messages
            .iter()
            .any(|message| message.role == sessions::Role::System
                && message
                    .content()
                    .contains(&child_scope.identity().session.session_id))
    );
    child_gate.open();
    assert_eq!(
        bounded(child_sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert!(!child_scope.session().is_active());
    assert!(
        ChildBlocker {
            children: parent.children().clone(),
            owner_session_id: parent.identity().session.session_id.clone()
        }
        .observe()
        .await
        .unwrap()
        .is_none()
    );
    gates[1].open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.endings().await, 1);
    assert_eq!(root.provider.requests.lock().unwrap().len(), 2);
    h.close().await;
}

#[tokio::test]
async fn automatic_direct_child_completion_restarts_parent_once_with_one_active_work_reminder() {
    let h = Harness::new();
    let parent = h.scope(None, "root").await;
    let child_scope = h
        .scope_with_delivery(Some(&parent), "worker", CompletionDelivery::Automatic)
        .await;
    let child = h.factory.get("worker");
    let child_gate = child.gates(1).remove(0);
    let child_done = child
        .session
        .enqueue_execution(
            vec![ConversationPart::text("child work")],
            id(),
            None,
            None,
            Arc::new(NeverCancelled),
        )
        .unwrap();
    child_gate.entered().await;
    let root = h.factory.get("root");
    let subscription = root.broker.subscribe();
    let gates = root.gates(3);
    let sent = root.send("finish").await;
    gates[0].entered().await;
    gates[0].open();
    gates[1].entered().await;
    assert_eq!(root.endings().await, 0);
    child_gate.open();
    bounded(child_done.join()).await.unwrap();
    gates[1].open();
    gates[2].entered().await;
    gates[2].open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.provider.requests.lock().unwrap().len(), 3);
    assert_eq!(root.endings().await, 2);
    let mut notices = 0;
    while let Some(event) = subscription.try_next() {
        if event.has_agent_notice() && event.agent_notice().kind == "completion_blocker" {
            notices += 1;
        }
    }
    assert_eq!(notices, 1);
    {
        let requests = root.provider.requests.lock().unwrap();
        assert!(requests[2].messages.iter().any(|message| {
            message.role == sessions::Role::System
                && message
                    .content()
                    .contains(&child_scope.identity().session.session_id)
        }));
    }
    assert_eq!(
        root.history
            .conversation()
            .await
            .unwrap()
            .iter()
            .filter(|entry| entry.message.role == MessageRole::Assistant)
            .count(),
        3
    );
    h.close().await;
}

#[tokio::test]
async fn scope_excludes_active_sibling_grandchild_and_foreign_process_owner() {
    let h = Harness::new();
    let root_scope = h.scope(None, "root").await;
    let monitored_scope = h.scope(Some(&root_scope), "monitored").await;
    let sibling_scope = h.scope(Some(&root_scope), "sibling").await;
    let idle_child = h.scope(Some(&monitored_scope), "idle-child").await;
    let grandchild_scope = h.scope(Some(&idle_child), "grandchild").await;
    let root = h.factory.get("root");
    root.processes
        .0
        .lock()
        .unwrap()
        .push(ActiveWorkObservation {
            id: "root/foreign".into(),
            name: "foreign".into(),
            state: ActiveWorkState::Running,
        });
    let sibling = h.factory.get("sibling");
    let grandchild = h.factory.get("grandchild");
    let sibling_gate = sibling.gates(1).remove(0);
    let grandchild_gate = grandchild.gates(1).remove(0);
    let sibling_sent = sibling.send("held sibling").await;
    let grandchild_sent = grandchild.send("held grandchild").await;
    sibling_gate.entered().await;
    grandchild_gate.entered().await;
    assert!(sibling_scope.session().is_active());
    assert!(grandchild_scope.session().is_active());
    assert!(!idle_child.session().is_active());
    let monitored = h.factory.get("monitored");
    let subscription = monitored.broker.subscribe();
    let sent = monitored.send("finish independently").await;
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(monitored.endings().await, 1);
    assert_eq!(monitored.provider.requests.lock().unwrap().len(), 1);
    while let Some(event) = subscription.try_next() {
        assert!(!event.has_agent_notice() || event.agent_notice().kind != "completion_blocker");
    }
    assert_eq!(root.processes.active().len(), 1);
    sibling_gate.open();
    grandchild_gate.open();
    bounded(sibling_sent.execution.join()).await.unwrap();
    bounded(grandchild_sent.execution.join()).await.unwrap();
    h.close().await;
}

#[tokio::test]
async fn hidden_pending_running_failed_tasks_require_explicit_resolution_before_terminal() {
    for state in [TaskState::Pending, TaskState::Running, TaskState::Failed] {
        let h = Harness::new();
        let _scope = h.scope(None, "root").await;
        let root = h.factory.get("root");
        *root.tasks.values.lock().unwrap() = vec![task(state)];
        let gates = root.gates(2);
        let sent = root.send("finish").await;
        gates[0].entered().await;
        gates[0].open();
        gates[1].entered().await;
        assert_eq!(root.endings().await, 0);
        assert!(!sent.execution.is_finished());
        let expected = format!(
            "hidden-owned [{}]",
            match state {
                TaskState::Pending => "pending",
                TaskState::Running => "running",
                TaskState::Failed => "failed",
                _ => unreachable!(),
            }
        );
        assert!(
            root.provider.requests.lock().unwrap()[1]
                .messages
                .iter()
                .any(|message| message.content().contains(&expected))
        );
        assert_eq!(root.tasks.values.lock().unwrap()[0].state, state);
        root.tasks.values.lock().unwrap()[0].state = TaskState::Succeeded;
        gates[1].open();
        assert_eq!(
            bounded(sent.execution.join()).await.unwrap().status,
            ExecutionStatus::Succeeded
        );
        assert_eq!(root.endings().await, 1);
        assert_eq!(root.provider.requests.lock().unwrap().len(), 2);
        h.close().await;
    }
}

#[tokio::test]
async fn local_domain_process_observation_blocks_until_owner_reports_resolution() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    root.processes
        .0
        .lock()
        .unwrap()
        .push(ActiveWorkObservation {
            id: "root/compiler".into(),
            name: "compiler".into(),
            state: ActiveWorkState::Running,
        });
    let gates = root.gates(2);
    let sent = root.send("finish").await;
    gates[0].entered().await;
    gates[0].open();
    gates[1].entered().await;
    assert_eq!(root.endings().await, 0);
    assert!(
        root.provider.requests.lock().unwrap()[1]
            .messages
            .iter()
            .any(|message| message
                .content()
                .contains("Running processes:\n- root/compiler (name: compiler)"))
    );
    assert_eq!(root.processes.active().len(), 1);
    root.processes.0.lock().unwrap().clear();
    gates[1].open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.endings().await, 1);
    h.close().await;
}

#[tokio::test]
async fn reminder_changed_after_construction_retains_candidate_and_clearing_permits_one_terminal() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    let gates = root.gates(2);
    let sent = root.send("finish").await;
    gates[0].entered().await;
    root.session
        .set_exit_reminder(
            "goal".into(),
            "changed after construction".into(),
            Arc::new(NeverCancelled),
        )
        .unwrap()
        .join()
        .await
        .unwrap();
    gates[0].open();
    gates[1].entered().await;
    assert_eq!(root.endings().await, 0);
    assert!(
        root.provider.requests.lock().unwrap()[1]
            .messages
            .iter()
            .any(|message| message.role == sessions::Role::System
                && message.content().contains("changed after construction"))
    );
    assert_eq!(
        root.provider.requests.lock().unwrap()[1]
            .messages
            .iter()
            .filter(|message| message.role == sessions::Role::Assistant)
            .count(),
        1
    );
    assert_eq!(
        root.events()
            .await
            .iter()
            .filter(|event| event.has_agent_notice()
                && event.agent_notice().kind == "completion_blocker")
            .count(),
        1
    );
    root.session
        .clear_exit_reminder("goal".into(), Arc::new(NeverCancelled))
        .unwrap()
        .join()
        .await
        .unwrap();
    gates[1].open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.endings().await, 1);
    assert_eq!(
        root.history
            .conversation()
            .await
            .unwrap()
            .iter()
            .filter(|entry| entry.message.role == MessageRole::Assistant)
            .count(),
        2
    );
    assert!(root.session.backend().reminders().titles().await.is_empty());
    h.close().await;
}

#[tokio::test]
async fn pending_asks_active_work_and_exit_reminders_are_collected_in_order_with_one_candidate() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    *root.tasks.values.lock().unwrap() = vec![task(TaskState::Failed)];
    root.session
        .backend()
        .reminders()
        .set("goal", "do not finish", &NeverCancelled)
        .await
        .unwrap();
    let mut asks = Vec::new();
    for name in ["zeta", "alpha"] {
        let _asker_scope = h.scope(None, name).await;
        let asker = h.factory.get(name).asks.clone();
        let recipient = root.asks.clone();
        asks.push(tokio::spawn(async move {
            asker
                .ask(&recipient, "Choose".into(), &NeverCancelled)
                .await
        }));
    }
    bounded(async {
        while root.asks.pending().len() != 2 || root.delivery.0.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let gates = root.gates(2);
    let subscription = root.broker.subscribe();
    let sent = root.send("finish").await;
    gates[0].entered().await;
    gates[0].open();
    gates[1].entered().await;
    assert_eq!(root.endings().await, 0);
    assert_eq!(root.tasks.observations.load(Ordering::SeqCst), 1);
    let expected_notices = {
        let requests = root.provider.requests.lock().unwrap();
        let messages = &requests[1].messages;
        let ask = messages
            .iter()
            .position(|message| {
                message.role == sessions::Role::System
                    && message.content()
                        == "Pending asks:\n- alpha\n- zeta\nReply before finishing."
            })
            .unwrap();
        let work = messages
            .iter()
            .position(|message| {
                message.role == sessions::Role::System
                    && message.content().contains("hidden-owned [failed]")
            })
            .unwrap();
        let exit = messages
            .iter()
            .position(|message| {
                message.role == sessions::Role::System
                    && message.content().contains("do not finish")
            })
            .unwrap();
        assert!(ask < work && work < exit);
        assert_eq!(
            requests[1]
                .messages
                .iter()
                .filter(|message| message.role == sessions::Role::Assistant)
                .count(),
            1
        );
        [ask, work, exit]
            .map(|index| format!("Completion blocker injected\n{}", messages[index].content()))
    };
    let events = root.events().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.has_agent_notice()
                && event.agent_notice().kind == "completion_blocker")
            .count(),
        1
    );
    let mut notices = Vec::new();
    while let Some(event) = subscription.try_next() {
        if event.has_agent_notice() && event.agent_notice().kind == "completion_blocker" {
            notices.push(event.agent_notice().notice.clone());
        }
    }
    assert_eq!(notices, expected_notices);
    let reply = " yes\nplain-text reply ";
    for request in root.asks.pending() {
        assert_eq!(request.message, "Choose");
        root.asks.reply(&request.id, reply.into()).unwrap();
    }
    for ask in asks {
        assert_eq!(
            bounded(ask).await.unwrap().unwrap(),
            AgentAskReply::Replied(reply.into())
        );
    }
    assert!(root.asks.pending().is_empty());
    root.tasks.values.lock().unwrap().clear();
    root.session
        .backend()
        .reminders()
        .clear("goal", &NeverCancelled)
        .await
        .unwrap();
    gates[1].open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    assert_eq!(root.endings().await, 1);
    assert_eq!(root.provider.requests.lock().unwrap().len(), 2);
    h.close().await;
}

#[tokio::test]
async fn wait_wakes_on_incoming_agent_task_process_question_and_ordinary_causes() {
    for cause in [
        Some("researcher completion"),
        Some("AgentTask graph graph-call completion"),
        Some("process compiler completion"),
        Some("child question"),
        None,
    ] {
        let h = Harness::new();
        let _scope = h.scope(None, "root").await;
        let root = h.factory.get("root");
        let service = root.wait_service();
        let mut waiting =
            Box::pin(service.wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled));
        assert_pending(waiting.as_mut()).await;
        let sent = root
            .session
            .send(
                vec![ConversationPart::text("wakeup")],
                id(),
                protocol::Delivery::DELIVERY_STEER,
                IncomingActivity {
                    name: "notification".into(),
                    cause: cause.map(str::to_owned),
                    ..IncomingActivity::default()
                },
                Arc::new(NeverCancelled),
            )
            .await
            .unwrap();
        assert_eq!(
            bounded(waiting).await.unwrap(),
            cause.map_or_else(
                || "wait interrupted".into(),
                |cause| format!("wait interrupted due to {cause}")
            )
        );
        bounded(sent.execution.join()).await.unwrap();
        h.close().await;
    }
}

#[tokio::test]
async fn wait_observes_already_pending_durable_input_without_starting_a_provider() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    root.session
        .record(
            vec![ConversationPart::text("already here")],
            id(),
            protocol::Delivery::DELIVERY_STEER,
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    assert_eq!(
        bounded(
            root.wait_service()
                .wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled)
        )
        .await
        .unwrap(),
        "wait interrupted"
    );
    assert!(root.provider.requests.lock().unwrap().is_empty());
    h.close().await;
}

#[tokio::test]
async fn cancelled_and_dropped_waits_release_registration_without_erasing_blockers() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    *root.tasks.values.lock().unwrap() = vec![task(TaskState::Failed)];
    root.session
        .backend()
        .reminders()
        .set("goal", "still needed", &NeverCancelled)
        .await
        .unwrap();
    let service = root.wait_service();
    let cancel = Signal::new();
    let mut waiting = Box::pin(service.wait(WaitDuration::new(10_000).unwrap(), &cancel));
    assert_pending(waiting.as_mut()).await;
    cancel.cancel();
    assert!(matches!(bounded(waiting).await, Err(TurnError::Cancelled)));
    let mut dropped = Box::pin(service.wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled));
    assert_pending(dropped.as_mut()).await;
    drop(dropped);
    assert!(
        bounded(
            root.session
                .wait_for_incoming_input(Duration::ZERO, &NeverCancelled)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        root.tasks.values.lock().unwrap()[0].state,
        TaskState::Failed
    );
    assert_eq!(root.session.backend().reminders().titles().await, ["goal"]);
    assert!(
        root.active_work()
            .build()
            .await
            .unwrap()
            .unwrap()
            .contains("hidden-owned [failed]")
    );
    assert!(root.provider.requests.lock().unwrap().is_empty());
    h.close().await;
}

#[tokio::test]
async fn duplicate_input_does_not_wake_wait_but_new_input_wakes_and_promotes_once() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    let gate = root.gates(1).remove(0);
    let message_id = id();
    let sent = root
        .session
        .send(
            vec![ConversationPart::text("first")],
            message_id.clone(),
            protocol::Delivery::DELIVERY_STEER,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    gate.entered().await;
    let service = root.wait_service();
    let mut waiting = Box::pin(service.wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled));
    assert_pending(waiting.as_mut()).await;
    root.session
        .send(
            vec![ConversationPart::text("first")],
            message_id,
            protocol::Delivery::DELIVERY_STEER,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    assert_pending(waiting.as_mut()).await;
    root.session
        .send(
            vec![ConversationPart::text("wakeup")],
            id(),
            protocol::Delivery::DELIVERY_STEER,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    assert_eq!(bounded(waiting).await.unwrap(), "wait interrupted");
    gate.open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    let events = root.events().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.has_input_admitted())
            .count(),
        2
    );
    let conversation = root.history.conversation().await.unwrap();
    assert_eq!(
        conversation
            .iter()
            .filter(|entry| entry.message.role == MessageRole::User
                && entry.message.parts == [ConversationPart::text("wakeup")])
            .count(),
        1
    );
    h.close().await;
}

#[tokio::test]
async fn non_interrupting_steers_start_idle_turns_and_wait_for_normal_promotion() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    let gate = root.gates(1).remove(0);
    let sent = root
        .session
        .send(
            vec![ConversationPart::text("initial quiet")],
            id(),
            protocol::Delivery::DELIVERY_STEER_NON_INTERRUPTING,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    gate.entered().await;
    let quiet_id = id();
    root.session
        .send(
            vec![ConversationPart::text("pending quiet")],
            quiet_id.clone(),
            protocol::Delivery::DELIVERY_STEER_NON_INTERRUPTING,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    let service = root.wait_service();
    let mut waiting = Box::pin(service.wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled));
    assert_pending(waiting.as_mut()).await;
    root.session
        .send(
            vec![ConversationPart::text("pending quiet")],
            quiet_id,
            protocol::Delivery::DELIVERY_STEER_NON_INTERRUPTING,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    assert_pending(waiting.as_mut()).await;
    root.session
        .send(
            vec![ConversationPart::text("ordinary wakeup")],
            id(),
            protocol::Delivery::DELIVERY_STEER,
            IncomingActivity::default(),
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    assert_eq!(bounded(waiting).await.unwrap(), "wait interrupted");
    gate.open();
    assert_eq!(
        bounded(sent.execution.join()).await.unwrap().status,
        ExecutionStatus::Succeeded
    );
    let conversation = root.history.conversation().await.unwrap();
    let inputs = conversation
        .iter()
        .filter(|entry| entry.message.role == MessageRole::User)
        .map(|entry| entry.message.parts.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        inputs,
        [
            vec![ConversationPart::text("initial quiet")],
            vec![ConversationPart::text("pending quiet")],
            vec![ConversationPart::text("ordinary wakeup")],
        ]
    );
    assert_eq!(
        root.events()
            .await
            .iter()
            .filter(|event| event.has_input_admitted())
            .count(),
        3
    );
    h.close().await;
}

struct RejectPublication {
    history: AgentHistoryView,
    broker: Arc<EventBroker>,
    cancel: bool,
    attempts: Arc<AtomicUsize>,
}
impl EventPublisher for RejectPublication {
    type Event = Event;
    type Error = BrokerError;
    fn publish_committed<'a>(
        &'a self,
        committed: &'a Committed<Event>,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<(), OperationError<BrokerError>>> {
        Box::pin(async move {
            if !committed.value().has_agent_notice()
                || committed.value().agent_notice().kind != "completion_blocker"
            {
                return self.broker.publish_committed(committed, cancellation).await;
            }
            assert!(
                self.history
                    .repository()
                    .events()
                    .replay()
                    .await
                    .unwrap()
                    .contains(committed.value())
            );
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.cancel {
                Err(OperationError::Cancelled)
            } else {
                Err(OperationError::Failed(BrokerError::InvalidCapacity))
            }
        })
    }
    fn publish_transient<'a>(
        &'a self,
        event: Event,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<(), OperationError<BrokerError>>> {
        self.broker.publish_transient(event, cancellation)
    }
}

#[tokio::test]
async fn retained_feedback_publication_failure_or_cancellation_preserves_committed_notice_candidate_and_prompt()
 {
    for cancel in [false, true] {
        let h = Harness::new();
        *h.factory.publication_failure.lock().unwrap() = Some(cancel);
        let _scope = h.scope(None, "root").await;
        let root = h.factory.get("root");
        root.session
            .backend()
            .reminders()
            .set("goal", "still required", &NeverCancelled)
            .await
            .unwrap();
        let sent = root.send("question").await;
        let result = bounded(sent.execution.join()).await.unwrap();
        assert_eq!(
            result.status,
            if cancel {
                ExecutionStatus::Canceled
            } else {
                ExecutionStatus::Failed
            }
        );
        assert_eq!(h.factory.publication_attempts.load(Ordering::SeqCst), 1);
        let events = root.events().await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.has_agent_notice()
                    && event.agent_notice().kind == "completion_blocker")
                .count(),
            1
        );
        assert_eq!(root.endings().await, usize::from(cancel));
        let conversation = root.history.conversation().await.unwrap();
        assert_eq!(conversation.len(), 4 + usize::from(cancel));
        assert_eq!(conversation[0].message.role, MessageRole::User);
        assert_eq!(conversation[1].message.role, MessageRole::System);
        assert_eq!(conversation[2].message.role, MessageRole::Assistant);
        assert_eq!(
            conversation[2].message.parts,
            [ConversationPart::text("answer")]
        );
        assert_eq!(conversation[3].message.role, MessageRole::System);
        assert!(
            parrot_storage::events::content(&conversation[3].message.parts)
                .contains("still required")
        );
        assert_eq!(root.session.backend().reminders().titles().await, ["goal"]);
        h.close().await;
    }
}

#[tokio::test]
async fn real_append_failure_prevents_active_and_retained_feedback_publication() {
    for retained in [false, true] {
        let h = Harness::new();
        let _scope = h.scope(None, "root").await;
        let root = h.factory.get("root");
        if retained {
            root.session
                .backend()
                .reminders()
                .set("goal", "required", &NeverCancelled)
                .await
                .unwrap();
        } else {
            *root.tasks.values.lock().unwrap() = vec![task(TaskState::Failed)];
        }
        let gate = root.gates(1).remove(0);
        let sent = root.send("question").await;
        gate.entered().await;
        let subscription = root.broker.subscribe();
        *root.callback.close_after_observation.lock().unwrap() =
            Some(h.histories.repository.events().database().clone());
        gate.open();
        assert!(matches!(
            bounded(sent.execution.join()).await,
            Err(parrot_runtime::agent_turn::lifecycle::LifecycleError::Failed(message))
                if message.contains("session database is closed")
        ));
        assert!(
            root.callback
                .close_after_observation
                .lock()
                .unwrap()
                .is_none()
        );
        while let Some(event) = subscription.try_next() {
            assert!(!event.has_agent_notice() || event.agent_notice().kind != "completion_blocker");
        }
        assert_eq!(
            root.session.backend().reminders().titles().await,
            if retained { vec!["goal"] } else { vec![] }
        );
        if !retained {
            assert_eq!(
                root.tasks.values.lock().unwrap()[0].state,
                TaskState::Failed
            );
        }
        h.close().await;
    }
}

#[tokio::test]
async fn pending_ask_observation_pre_cancel_precedes_blocker_observation_and_reminder_render_count()
{
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    root.session
        .backend()
        .reminders()
        .set("goal", "required", &NeverCancelled)
        .await
        .unwrap();
    let cancel = Signal::new();
    cancel.cancel();
    let callback = root.callback.source.lock().unwrap().clone().unwrap();
    assert!(matches!(
        callback.get_pending_ask_reminder(&cancel).await,
        Err(TurnError::Cancelled)
    ));
    assert_eq!(root.tasks.observations.load(Ordering::SeqCst), 0);
    assert_eq!(root.endings().await, 0);
    let first = root
        .session
        .backend()
        .reminders()
        .build()
        .await
        .unwrap()
        .unwrap();
    let expected = templates()
        .render(
            "agent-session.exit-reminder",
            &[("reminders".into(), "- goal: required".into())],
            &NeverCancelled,
        )
        .unwrap();
    assert_eq!(first, expected);
    h.close().await;
}

#[tokio::test]
async fn actual_wait_timeout_includes_process_work_sections() {
    let h = Harness::new();
    let _scope = h.scope(None, "root").await;
    let root = h.factory.get("root");
    root.processes
        .0
        .lock()
        .unwrap()
        .push(ActiveWorkObservation {
            id: "root/compiler".into(),
            name: "compiler".into(),
            state: ActiveWorkState::Running,
        });
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        root.wait_service()
            .wait(WaitDuration::new(10_000).unwrap(), &NeverCancelled),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        result,
        "Wait timed out after 10000 ms.\nRunning processes:\n- root/compiler (name: compiler)"
    );
    assert_eq!(root.processes.active().len(), 1);
    h.close().await;
}

fn disabled_filter_settings() -> parrot_core::FilterSettings {
    parrot_core::FilterSettings {
        enabled: false,
        max_unfiltered_token_window: 0,
        filter_batch_size: 0,
        min_saving_percent: 10,
    }
}
