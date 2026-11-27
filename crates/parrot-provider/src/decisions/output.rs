use super::DecisionsEndpoint;
use super::wire::{
    DECISIONS_ENDPOINT, DecisionsAnswer, DecisionsQuestion, DecisionsRequest, DecisionsResponse,
};
use crate::http_stream::{
    HttpError, HttpRequest, HttpTransport, MAX_ERROR_BYTES, bearer_headers, endpoint_url,
};
use crate::routing::{auth::CredentialSources, builder::HttpClients};
use crate::sessions::{Error, provider::ApiKeySource};
use parrot_domain::contracts::async_ops::{BoxFuture, Cancellation, OperationError};
use parrot_domain::contracts::process_output::{
    ProcessOutputAssessor, ProcessOutputRegions, ProcessOutputSelection,
};
use parrot_foundation::config::models::{
    ModelSettings, ProcessOutputUsefulnessConfig, split_decision_model,
};
use serde::Serialize;
use std::sync::Arc;

const HEAD: &str = "is_head_useful";
const TAIL: &str = "is_tail_useful";
const MIDDLE: &str = "is_middle_useful";

/// Resolves output assessment independently of the command safety toggle.
pub struct DecisionOutputAssessorSource {
    credentials: Arc<dyn CredentialSources>,
    clients: Arc<dyn HttpClients>,
}

impl DecisionOutputAssessorSource {
    pub fn new(credentials: Arc<dyn CredentialSources>, clients: Arc<dyn HttpClients>) -> Self {
        Self {
            credentials,
            clients,
        }
    }

    pub fn resolve_for_model(
        &self,
        settings: &ModelSettings,
        model: &str,
    ) -> Result<Option<Arc<dyn ProcessOutputAssessor>>, Error> {
        let Some((provider_id, model_id)) = split_decision_model(model) else {
            return Ok(None);
        };
        let Some(config) = settings.providers.get(provider_id) else {
            return Ok(None);
        };
        if config.provider_type != "openrouter-decisions" {
            return Ok(None);
        }
        let endpoint = DecisionsEndpoint {
            id: provider_id.to_owned(),
            base_url: config.base_url.clone(),
            allow_insecure_localhost: config.allow_insecure_localhost,
            allow_insecure_remote: config.allow_insecure_remote,
        };
        Ok(Some(Arc::new(OutputAssessor {
            endpoint,
            model: model_id.to_owned(),
            question: settings.process_output_usefulness.clone(),
            api_key: self.credentials.api_key(provider_id, &config.api_key_env),
            transport: self
                .clients
                .resolve(&config.base_url, config.allow_invalid_tls_certificate)?
                .streaming,
        })))
    }
}

pub(super) struct OutputAssessor {
    pub(super) endpoint: DecisionsEndpoint,
    pub(super) model: String,
    pub(super) question: ProcessOutputUsefulnessConfig,
    pub(super) api_key: Arc<dyn ApiKeySource>,
    pub(super) transport: Arc<dyn HttpTransport>,
}

#[derive(Serialize)]
struct OutputState<'a> {
    command: &'a str,
    regions: RegionState<'a>,
    question_order: [&'static str; 3],
}

#[derive(Serialize)]
struct RegionState<'a> {
    head: &'a str,
    tail: &'a str,
    middle: &'a str,
}

fn failure(error: impl std::fmt::Display) -> OperationError<String> {
    OperationError::Failed(error.to_string())
}

fn http_failure(error: HttpError) -> OperationError<String> {
    match error {
        HttpError::Cancelled => OperationError::Cancelled,
        error => failure(error),
    }
}

fn answer(response: &DecisionsResponse, name: &str) -> Result<bool, OperationError<String>> {
    let answer = response
        .answers
        .get(name)
        .ok_or_else(|| failure(format!("No answer for {name}")))?;
    if answer.answer_type != DecisionsAnswer::BOOLEAN_TYPE {
        return Err(failure(format!("Unsupported or refused answer for {name}")));
    }
    let probability = answer
        .noul
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
        .ok_or_else(|| failure(format!("Invalid probability for {name}")))?;
    Ok(probability >= 0.5)
}

impl ProcessOutputAssessor for OutputAssessor {
    fn assess<'a>(
        &'a self,
        command: &'a str,
        regions: &'a ProcessOutputRegions,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<ProcessOutputSelection, OperationError<String>>> {
        Box::pin(async move {
            cancellation
                .check()
                .map_err(|_| OperationError::Cancelled)?;
            let question = |instructions: &str| {
                DecisionsQuestion::boolean(
                    instructions,
                    &self.question.useful_criteria,
                    &self.question.not_useful_criteria,
                )
            };
            let request = DecisionsRequest {
                model: self.model.clone(),
                questions: [
                    (HEAD.to_owned(), question(&self.question.head_instructions)),
                    (TAIL.to_owned(), question(&self.question.tail_instructions)),
                    (
                        MIDDLE.to_owned(),
                        question(&self.question.middle_instructions),
                    ),
                ]
                .into(),
                state: OutputState {
                    command,
                    regions: RegionState {
                        head: &regions.head,
                        tail: &regions.tail,
                        middle: &regions.middle,
                    },
                    question_order: [HEAD, TAIL, MIDDLE],
                },
            };
            let key = self.api_key.api_key(cancellation).await.map_err(|error| {
                if cancellation.is_cancelled() {
                    OperationError::Cancelled
                } else {
                    failure(error)
                }
            })?;
            let mut headers = bearer_headers(&self.endpoint.id, &key).map_err(http_failure)?;
            headers.push(("Accept".into(), "application/json".into()));
            headers.push((
                "User-Agent".into(),
                format!("parrot/{}", env!("CARGO_PKG_VERSION")),
            ));
            let mut response = self
                .transport
                .send(
                    HttpRequest {
                        method: "POST".into(),
                        endpoint: endpoint_url(
                            &self.endpoint.base_url,
                            DECISIONS_ENDPOINT,
                            self.endpoint.allow_insecure_localhost,
                            self.endpoint.allow_insecure_remote,
                        )
                        .map_err(http_failure)?,
                        headers,
                        content_type: Some("application/json".into()),
                        filter_content_headers: true,
                        body: serde_json::to_vec(&request).map_err(failure)?,
                    },
                    cancellation,
                )
                .await
                .map_err(http_failure)?;
            if !(200..300).contains(&response.status) {
                return Err(failure(format!(
                    "Output assessment HTTP {}",
                    response.status
                )));
            }
            let mut body = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = response
                    .body
                    .read(&mut buffer, cancellation)
                    .await
                    .map_err(http_failure)?;
                if count == 0 {
                    break;
                }
                body.extend_from_slice(&buffer[..count]);
                if body.len() > MAX_ERROR_BYTES {
                    return Err(failure("Output assessment response exceeds limit"));
                }
            }
            cancellation
                .check()
                .map_err(|_| OperationError::Cancelled)?;
            let response: DecisionsResponse = serde_json::from_slice(&body).map_err(failure)?;
            Ok(ProcessOutputSelection {
                head: answer(&response, HEAD)?,
                tail: answer(&response, TAIL)?,
                middle: answer(&response, MIDDLE)?,
            })
        })
    }
}
