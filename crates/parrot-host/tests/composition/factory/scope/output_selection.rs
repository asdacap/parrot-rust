use super::integrated_adapters::{reply, script};
use super::*;
use parrot_domain::contracts::process_output::{
    ProcessOutputAssessor, ProcessOutputAssessorResolver,
};
use parrot_provider::{
    decisions::DecisionOutputAssessorSource,
    http_stream::{ByteStream, HttpError, HttpRequest, HttpResponse, HttpTransport},
    responses_websocket::{ConnectedSocket, Connector, Headers, WebSocketError},
    routing::{
        auth::CredentialSources,
        builder::{HttpClients, SelectedHttpClient},
    },
    sessions::provider::{ApiKeySource, OAuthTokenSource},
};
use parrot_tools_process::process::execution::{LaunchSpec, ShellProcessExecution};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Deserialize)]
struct ObservedRegions {
    head: String,
    middle: String,
    tail: String,
}
#[derive(Deserialize)]
struct ObservedState {
    command: String,
    regions: ObservedRegions,
    question_order: Vec<String>,
}
#[derive(Deserialize)]
struct ObservedRequest {
    model: String,
    state: ObservedState,
    questions: BTreeMap<String, ObservedQuestion>,
}
#[derive(Deserialize)]
struct ObservedQuestion {
    instructions: String,
}

#[derive(Default)]
struct Decisions {
    requests: Mutex<Vec<ObservedRequest>>,
    fail: AtomicBool,
}
struct Body(Vec<u8>);
impl ByteStream for Body {
    fn read<'a>(
        &'a mut self,
        buffer: &'a mut [u8],
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<usize, HttpError>> {
        Box::pin(async move {
            let count = self.0.len().min(buffer.len());
            buffer[..count].copy_from_slice(&self.0[..count]);
            self.0.drain(..count);
            Ok(count)
        })
    }
}
impl HttpTransport for Decisions {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            self.requests
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request.body).unwrap());
            let body = if self.fail.load(Ordering::Acquire) {
                "invalid response"
            } else {
                r#"{"id":"output-decision","model":"fake","answers":{"is_head_useful":{"type":"noul","noul":0},"is_tail_useful":{"type":"noul","noul":0},"is_middle_useful":{"type":"noul","noul":1}}}"#
            };
            Ok(HttpResponse {
                status: 200,
                reason: "OK".into(),
                headers: Vec::new(),
                body: Box::new(Body(body.as_bytes().to_vec())),
            })
        })
    }
}
struct NoSocket;
impl Connector for NoSocket {
    fn connect<'a>(
        &'a self,
        _: &'a str,
        _: &'a Headers,
        _: Option<Duration>,
        _: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<ConnectedSocket, WebSocketError>> {
        Box::pin(async { panic!("decisions must not use WebSockets") })
    }
}
struct Clients(Arc<Decisions>);
impl HttpClients for Clients {
    fn resolve(&self, _: &str, _: bool) -> Result<SelectedHttpClient, Error> {
        Ok(SelectedHttpClient {
            streaming: self.0.clone(),
            images: self.0.clone(),
            connector: Arc::new(NoSocket),
        })
    }
}
struct Key;
impl ApiKeySource for Key {
    fn api_key<'a>(&'a self, _: &'a dyn Cancellation) -> BoxFuture<'a, Result<String, Error>> {
        Box::pin(async { Ok("fixture-key".into()) })
    }
    fn has_credential<'a>(&'a self, _: &'a dyn Cancellation) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async { Ok(true) })
    }
}
struct Credentials;
impl CredentialSources for Credentials {
    fn api_key(&self, _: &str, _: &str) -> Arc<dyn ApiKeySource> {
        Arc::new(Key)
    }
    fn oauth(&self, _: &str) -> Arc<dyn OAuthTokenSource> {
        panic!("decisions must not request OAuth")
    }
}
struct AssessorResolver {
    source: DecisionOutputAssessorSource,
    settings: parrot_foundation::config::models::ModelSettings,
}
impl ProcessOutputAssessorResolver for AssessorResolver {
    fn resolve(&self, model: &str) -> Result<Option<Arc<dyn ProcessOutputAssessor>>, String> {
        self.source
            .resolve_for_model(&self.settings, model)
            .map_err(|error| error.to_string())
    }
}
struct NativeLauncher {
    directory: PathBuf,
    blobs: PathBuf,
}
impl CapturedProcessLauncher for NativeLauncher {
    type Request = CommandRequest;
    type Security = SharedSecurity<Security>;
    fn launch(
        &self,
        request: CommandRequest,
        _: Self::Security,
        _: Arc<ProcessLifetime>,
    ) -> BoxFuture<'_, io::Result<Arc<dyn Execution>>> {
        Box::pin(async move {
            let mut spec = LaunchSpec::new("bash");
            spec.args = vec![
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                request.command.into(),
            ];
            spec.current_dir = Some(self.directory.clone());
            Ok(Arc::new(ShellProcessExecution::start_pipe(
                &spec,
                &self.blobs,
                15360,
            )?) as Arc<dyn Execution>)
        })
    }
}

async fn output_fixture(enabled: bool, decisions: Arc<Decisions>) -> Fixture {
    let observations = Arc::new(Mutex::new(Observations::default()));
    let observed = observations.clone();
    let mut fixture = Fixture::with_config(false, false, None, None, Arc::new(Policies), move |config| {
        let content = format!("process_output_usefulness_enabled: {enabled}\ndecision_model: decisions/first\nproviders:\n  decisions:\n    type: openrouter-decisions\n    base_url: https://decisions.invalid/api/v1\n");
        let (configuration, _) = PromptTemplateCatalog::from_content(&content, &BTreeMap::from([("HOME".into(), config.launch_directory.to_string_lossy().into_owned())])).unwrap();
        let configuration = Arc::new(configuration);
        config.output_assessor = Some(Arc::new(AssessorResolver { source: DecisionOutputAssessorSource::new(Arc::new(Credentials), Arc::new(Clients(decisions))), settings: configuration.models.clone() }));
        config.safety_classifier_defaults = (false, "decisions/first".into());
        let actual = AuthoritativeAgentSource::new(AgentSourceConfig {
            configuration,
            router: config.router.clone(),
            filesystem: Files::<SharedSecurity<Security>>(PhantomData),
            launcher: Arc::new(NativeLauncher { directory: config.launch_directory.clone(), blobs: config.launch_directory.join("process-blobs") }),
            permission_authority: Arc::new(|_, _| Ok(Arc::new(NoExternal))),
            web_fetcher: Arc::new(WebFetcher::new(Arc::new(PublicAddressPolicy), Arc::new(NoExternal), Arc::new(NoExternal), Options::default())),
            prompts: vec![Arc::new(RoutingPrompt(Arc::new(Mutex::new(Vec::new()))))],
            clock: Arc::new(FixtureClock::default()),
            profiles: ModelProfiles::new(&BTreeMap::new()),
        });
        config.source = Arc::new(ObservedSource { actual: Arc::new(actual), observations: observed });
    }).await;
    fixture.observations = observations;
    fixture
}

const COMMAND: &str = "printf 'head-1\\nhead-2\\nhead-3\\nhead-4\\nhead-5\\n'; printf 'useful-middle-%080000d\\n' 0; printf 'tail-1\\ntail-2\\ntail-3\\ntail-4\\ntail-5\\n'";

async fn invoke(
    fixture: &Fixture,
    hosted: &Arc<dyn HostedSession>,
    id: &str,
    name: &str,
    arguments: Value,
) -> String {
    let marker = format!("output-selection-{id}");
    let mut completion = reply("");
    completion
        .tool_calls
        .push(parrot_provider::sessions::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        });
    script(fixture, &marker, completion, None);
    script(fixture, &marker, reply("finished"), None);
    hosted
        .send(
            vec![ConversationPart::text(marker)],
            format!("input-{id}"),
            parrot_domain::protocol::messages::parrot::Delivery::DELIVERY_STEER,
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let events = fixture.user().lease.events.replay().await.unwrap();
            if let Some(event) = events
                .iter()
                .find(|event| event.has_tool_finished() && event.tool_finished().tool_call_id == id)
            {
                return event.tool_finished().result.as_ref().unwrap().clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}
async fn idle(fixture: &Fixture) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.root().session().is_active() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn non_interrupting_steer_preserves_process_wait_until_completion_or_ordinary_steer() {
    use parrot_domain::protocol::messages::parrot::Delivery;
    use parrot_tools_process::process::ownership::owner::ShellProcessOwner;

    for interrupt_after_quiet in [false, true] {
        let fixture = output_fixture(false, Arc::new(Decisions::default())).await;
        let hosted = fixture.open().await.unwrap();
        let arguments = json!({
            "command": "touch steer-ready; while [[ ! -f steer-release ]]; do sleep 0.01; done; printf 'quiet-completed\\n'",
            "name": "steer-process",
            "timeout_ms": 10000,
        });
        let mut invocation = Box::pin(invoke(
            &fixture,
            &hosted,
            "steer-wait",
            "exec_command",
            arguments,
        ));
        let ready = async {
            while !fixture.root.join("workspace/steer-ready").exists() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = invocation.as_mut() => panic!("process returned before release: {result}"),
            ready = tokio::time::timeout(Duration::from_secs(20), ready) => ready.unwrap(),
        }
        hosted
            .send(
                vec![ConversationPart::text("quiet guidance")],
                "quiet-guidance".into(),
                Delivery::DELIVERY_STEER_NON_INTERRUPTING,
                Arc::new(NeverCancelled),
            )
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), invocation.as_mut())
                .await
                .is_err(),
            "a non-interrupting steer must not yield a running process"
        );
        if interrupt_after_quiet {
            hosted
                .send(
                    vec![ConversationPart::text("ordinary guidance")],
                    "ordinary-guidance".into(),
                    Delivery::DELIVERY_STEER,
                    Arc::new(NeverCancelled),
                )
                .await
                .unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), invocation.as_mut())
                .await
                .unwrap();
            assert!(result.contains("Process output is streaming"), "{result}");
            let owner = fixture.root().get_service::<ShellProcessOwner>().unwrap();
            assert!(
                owner
                    .observe_active()
                    .iter()
                    .any(|process| process.name == "steer-process")
            );
            let claim = owner.claim("steer-process").await.unwrap();
            std::fs::write(fixture.root.join("workspace/steer-release"), "").unwrap();
            let completed = tokio::time::timeout(
                Duration::from_secs(5),
                claim.wait(None, Box::pin(std::future::pending()), &NeverCancelled),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(!completed.running);
            let result = completed.result.unwrap();
            assert_eq!(result.exit_code, 0);
            assert!(result.stdout.contains("quiet-completed"));
        } else {
            std::fs::write(fixture.root.join("workspace/steer-release"), "").unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), invocation.as_mut())
                .await
                .unwrap();
            assert!(result.contains("quiet-completed"), "{result}");
            assert!(!result.contains("Process output is streaming"), "{result}");
        }
        drop(invocation);
        idle(&fixture).await;
        let events = fixture.user().lease.events.replay().await.unwrap();
        let quiet = events
            .iter()
            .find(|event| {
                event.has_input_admitted() && event.input_admitted().message_id == "quiet-guidance"
            })
            .unwrap()
            .input_admitted();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.has_input_promoted()
                    && event.input_promoted().input_id == quiet.input_id)
                .count(),
            1
        );
        hosted.close().await.unwrap();
    }
}

#[tokio::test]
async fn selected_process_output_survives_final_settlement_and_live_model_changes() {
    let decisions = Arc::new(Decisions::default());
    let fixture = output_fixture(true, decisions.clone()).await;
    let hosted = fixture.open().await.unwrap();
    let result = invoke(
        &fixture,
        &hosted,
        "selected-sync",
        "exec_command",
        json!({"command":COMMAND}),
    )
    .await;
    assert!(result.len() > 65536);
    assert!(result.contains("useful-middle-"));
    assert!(!result.contains("head-1"));
    assert!(!result.contains("tail-5"));
    assert!(!result.contains("Tool output exceeded 64 KiB"));
    idle(&fixture).await;
    assert!(fixture.requests.lock().unwrap().iter().any(|request| {
        request
            .messages
            .iter()
            .any(|message| message.content().contains(&result))
    }));
    {
        let requests = decisions.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "first");
        assert_eq!(requests[0].state.command, COMMAND);
        assert_eq!(
            requests[0].state.question_order,
            ["is_head_useful", "is_tail_useful", "is_middle_useful"]
        );
        assert_eq!(requests[0].questions.len(), 3);
        assert!(
            requests[0].questions["is_middle_useful"]
                .instructions
                .contains("entire middle")
        );
        let payload = format!(
            "{}{}{}",
            requests[0].state.regions.head,
            requests[0].state.regions.middle,
            requests[0].state.regions.tail
        );
        assert!(payload.starts_with("[stdout]\nhead-1"));
        assert!(payload.ends_with("tail-5\n"));
        assert!(payload.len() > 80000);
        let files = std::fs::read_dir(fixture.root.join("workspace/process-blobs")).unwrap();
        assert!(
            files
                .filter_map(Result::ok)
                .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
                .any(|blob| blob.starts_with("Process exited") && blob.ends_with(&payload))
        );
    }
    fixture.user().safety.set_model("decisions/second");
    let command = format!("while [[ ! -f release-output ]]; do :; done; {COMMAND}");
    let yielded = invoke(
        &fixture,
        &hosted,
        "selected-async",
        "exec_command",
        json!({"command":command,"name":"output-selection-background","run_async":true}),
    )
    .await;
    assert!(yielded.contains("Process output is streaming"));
    std::fs::write(fixture.root.join("workspace/release-output"), "").unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let events = fixture.user().lease.events.replay().await.unwrap();
            if let Some(text) = events
                .iter()
                .filter(|event| event.has_input_admitted())
                .flat_map(|event| event.input_admitted().parts.iter())
                .find_map(|part| {
                    part.has_text().then(|| part.text()).filter(|text| {
                        text.contains("output-selection-background")
                            && text.contains("useful-middle-")
                    })
                })
            {
                return text.to_owned();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(delivered.len() > 65536);
    assert!(!delivered.contains("head-1"));
    assert_eq!(decisions.requests.lock().unwrap()[1].model, "second");
    assert_eq!(decisions.requests.lock().unwrap().len(), 2);
    idle(&fixture).await;
    hosted.close().await.unwrap();
}

#[tokio::test]
async fn parallel_exec_commands_each_wait_for_their_own_completion() {
    let fixture = output_fixture(false, Arc::new(Decisions::default())).await;
    let hosted = fixture.open().await.unwrap();
    let marker = "output-selection-parallel";
    let ids = ["parallel-1", "parallel-2"];
    let mut completion = reply("");
    for id in ids {
        completion
            .tool_calls
            .push(parrot_provider::sessions::ToolCall {
                id: id.into(),
                name: "exec_command".into(),
                arguments_json: json!({"command": format!("sleep 0.3; echo finished-{id}")})
                    .to_string(),
            });
    }
    script(&fixture, marker, completion, None);
    script(&fixture, marker, reply("finished"), None);
    hosted
        .send(
            vec![ConversationPart::text(marker)],
            "input-parallel".into(),
            parrot_domain::protocol::messages::parrot::Delivery::DELIVERY_STEER,
            Arc::new(NeverCancelled),
        )
        .await
        .unwrap();
    let results = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let events = fixture.user().lease.events.replay().await.unwrap();
            let results: Vec<String> = ids
                .iter()
                .filter_map(|id| {
                    events
                        .iter()
                        .find(|event| {
                            event.has_tool_finished() && event.tool_finished().tool_call_id == *id
                        })
                        .map(|event| event.tool_finished().result.as_ref().unwrap().clone())
                })
                .collect();
            if results.len() == ids.len() {
                return results;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for (id, result) in ids.iter().zip(&results) {
        assert!(
            !result.contains("Process yielded"),
            "{id} yielded: {result}"
        );
        assert!(result.contains(&format!("finished-{id}")), "{id}: {result}");
    }
    idle(&fixture).await;
    hosted.close().await.unwrap();
}

#[tokio::test]
async fn disabled_or_failed_assessment_keeps_legacy_process_preview() {
    for enabled in [false, true] {
        let decisions = Arc::new(Decisions::default());
        decisions.fail.store(true, Ordering::Release);
        let fixture = output_fixture(enabled, decisions.clone()).await;
        let hosted = fixture.open().await.unwrap();
        let result = invoke(
            &fixture,
            &hosted,
            "fallback",
            "exec_command",
            json!({"command":COMMAND}),
        )
        .await;
        assert!(result.contains("Preview of saved output:"));
        assert!(!result.contains("Selected saved output:"));
        assert!(result.len() < 65536);
        assert_eq!(
            decisions.requests.lock().unwrap().len(),
            usize::from(enabled)
        );
        idle(&fixture).await;
        hosted.close().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_oversized_tool_output_still_spills() {
    let decisions = Arc::new(Decisions::default());
    let fixture = output_fixture(true, decisions.clone()).await;
    let hosted = fixture.open().await.unwrap();
    let payload = "ordinary-payload ".repeat(6000);
    integrated_adapters::set_tasks(&fixture, &fixture.root(), json!([{"name":"large-task","description":"not run","payload":payload,"acceptance_criteria":"not run","state":"canceled"}])).await;
    idle(&fixture).await;
    let result = invoke(
        &fixture,
        &hosted,
        "ordinary-large",
        "get_agent_tasks",
        json!({"name":"large-task"}),
    )
    .await;
    assert!(result.contains("Tool output exceeded 64 KiB"));
    assert!(!result.contains(&payload));
    assert!(decisions.requests.lock().unwrap().is_empty());
    idle(&fixture).await;
    hosted.close().await.unwrap();
}
