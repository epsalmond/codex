//! Verifies that an agent role can run its child on a different configured model provider,
//! complete a wake/followup round trip, isolate provider credentials, and send expected request
//! fields (including `prompt_cache_key`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use codex_config::config_toml::AgentLifetime;
use codex_core::CodexThread;
use codex_core::config::AgentRoleConfig;
use codex_core::config::Config;
use codex_features::AgentPolling;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::received_responses_requests;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_routed_streaming_sse_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio::time::timeout_at;

const ROOT_PROMPT: &str = "spawn the local worker";
const CHILD_PROMPT: &str = "summarize the local notes";
const CHILD_QUESTION: &str = "local draft ready; should I include the appendix?";
const FOLLOWUP_PROMPT: &str = "yes, include the appendix";
const CHILD_FINAL_ANSWER: &str = "local notes finalized with appendix";
const SPAWN_CALL_ID: &str = "spawn-local-worker";
const FOLLOWUP_CALL_ID: &str = "followup-local-worker";
const LOCAL_ROLE: &str = "local-worker";
const LOCAL_PROVIDER: &str = "local-provider";
const LOCAL_MODEL: &str = "local-only-model";
const ROOT_API_KEY: &str = "root-primary-secret";
const LOCAL_BEARER_TOKEN: &str = "local-provider-secret";
const LOCAL_CUSTOM_HEADER: &str = "x-local-provider";
const LOCAL_CUSTOM_HEADER_VALUE: &str = "local-provider-header-value";
const SETTLE: Duration = Duration::from_millis(750);

struct LocalRoleOptions {
    base_url: Option<String>,
    bearer_token: Option<&'static str>,
    custom_header: Option<(&'static str, &'static str)>,
    reasoning_effort: Option<&'static str>,
    lifetime: Option<AgentLifetime>,
}

#[derive(Clone, Debug)]
struct CapturedLocalRequest {
    headers: Vec<(String, String)>,
    body: Value,
}

impl CapturedLocalRequest {
    fn from_raw(raw_headers: &str, body_bytes: &[u8]) -> Self {
        let headers = raw_headers
            .lines()
            .skip(1)
            .filter_map(|line| {
                let line = line.trim_end_matches('\r');
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();
        let body = serde_json::from_slice(body_bytes)
            .expect("alternate-provider request body should be valid JSON");
        Self { headers, body }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn body_contains_text(&self, text: &str) -> bool {
        self.body.to_string().contains(text)
    }
}

fn gated_sse_chunk(gate: oneshot::Receiver<()>, events: Vec<Value>) -> StreamingSseChunk {
    StreamingSseChunk {
        gate: Some(gate),
        body: sse(events),
    }
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    let body = match request
        .headers
        .get("content-encoding")
        .and_then(|encoding| encoding.to_str().ok())
    {
        Some(encoding) if encoding.eq_ignore_ascii_case("zstd") => {
            zstd::stream::decode_all(std::io::Cursor::new(&request.body)).ok()
        }
        _ => Some(request.body.clone()),
    };
    body.and_then(|body| String::from_utf8(body).ok())
        .is_some_and(|body| body.contains(text))
}

fn is_child_request(request: &wiremock::Request) -> bool {
    body_contains(request, CHILD_PROMPT) && !body_contains(request, ROOT_PROMPT)
}

fn request_thread_id(body: &Value) -> Option<&str> {
    body["client_metadata"]["thread_id"].as_str()
}

fn agent_message_texts(body: &Value) -> Vec<String> {
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "agent_message")
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|content| content["text"].as_str().map(str::to_string))
        .collect()
}

/// Counts how many requests deliver `needle` inside an `agent_message` input for the first time.
fn deliveries(bodies: &[Value], needle: &str) -> usize {
    let mut seen = 0;
    let mut delivered = 0;
    for body in bodies {
        let count = agent_message_texts(body)
            .iter()
            .filter(|text| text.contains(needle))
            .count();
        if count > seen {
            delivered += count - seen;
            seen = count;
        }
    }
    delivered
}

async fn assert_no_turn_starts(codex: &CodexThread, window: Duration) {
    let deadline = Instant::now() + window;
    while let Ok(event) = timeout_at(deadline, codex.next_event()).await {
        let event = event.expect("event stream should stay open");
        assert!(
            !matches!(event.msg, EventMsg::TurnStarted(_)),
            "unexpected turn start"
        );
    }
}

fn assert_no_header_contains(requests: &[wiremock::Request], forbidden: &str, context: &str) {
    for request in requests {
        for (name, value) in &request.headers {
            let value = value.to_str().unwrap_or_default();
            assert!(
                !value.contains(forbidden),
                "{context}: header `{name}` leaked forbidden value `{forbidden}`"
            );
        }
    }
}

fn assert_no_captured_header_contains(
    requests: &[CapturedLocalRequest],
    forbidden: &str,
    context: &str,
) {
    for request in requests {
        for (name, value) in &request.headers {
            assert!(
                !value.contains(forbidden),
                "{context}: header `{name}` leaked forbidden value `{forbidden}`"
            );
        }
    }
}

fn assert_alternate_provider_request_fields(
    request: &CapturedLocalRequest,
    child_thread_id: ThreadId,
    root_thread_id: ThreadId,
    expected_reasoning_effort: Option<&str>,
) {
    let body = &request.body;
    let child_id = child_thread_id.to_string();
    let session_id = root_thread_id.to_string();
    assert_eq!(body["model"], json!(LOCAL_MODEL));
    assert_eq!(request_thread_id(body), Some(child_id.as_str()));
    assert_ne!(child_id, session_id);
    assert_eq!(body["client_metadata"]["session_id"], json!(session_id));
    assert_eq!(body["prompt_cache_key"], json!(session_id));
    assert_eq!(request.header("session-id"), Some(session_id.as_str()));
    assert_eq!(request.header("thread-id"), Some(child_id.as_str()));
    assert_eq!(body["store"], json!(false));
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["tool_choice"], json!("auto"));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(
        body.get("stream_options"),
        None,
        "OpenAI-only stream_options should be omitted for alternate providers"
    );
    assert_eq!(
        body.get("service_tier"),
        None,
        "service_tier should be omitted when not configured and fallback model metadata advertises no service_tiers"
    );
    let reasoning = body["reasoning"]
        .as_object()
        .expect("child request should include reasoning object");
    assert_eq!(
        reasoning.get("context"),
        None,
        "fallback alternate-provider models should not send responses-lite reasoning.context"
    );
    if let Some(effort) = expected_reasoning_effort {
        assert_eq!(reasoning.get("effort"), Some(&json!(effort)));
    }
}

fn configure_local_role(config: &mut Config, role_provider: &str, options: LocalRoleOptions) {
    for feature in [Feature::Collab, Feature::MultiAgentV2] {
        config
            .features
            .enable(feature)
            .expect("test config should allow feature update");
    }
    config.multi_agent_v2.agent_polling = AgentPolling::Disabled;
    config.model_provider.request_max_retries = Some(0);
    config.model_provider.stream_max_retries = Some(0);
    config.model_provider.supports_websockets = false;
    if let Some(base_url) = options.base_url {
        let http_headers = options
            .custom_header
            .map(|(name, value)| HashMap::from([(name.to_string(), value.to_string().into())]));
        let local_provider = ModelProviderInfo {
            name: "Local".to_string(),
            base_url: Some(base_url),
            requires_openai_auth: false,
            env_key: None,
            experimental_bearer_token: options.bearer_token.map(Into::into),
            http_headers,
            env_http_headers: None,
            supports_websockets: false,
            ..config.model_provider.clone()
        };
        config
            .model_providers
            .insert(LOCAL_PROVIDER.to_string(), local_provider);
    }
    let role_path = config.codex_home.join("local-worker.toml");
    let mut role_toml =
        format!("model_provider = \"{role_provider}\"\nmodel = \"{LOCAL_MODEL}\"\n");
    if let Some(effort) = options.reasoning_effort {
        role_toml.push_str(&format!("model_reasoning_effort = \"{effort}\"\n"));
    }
    std::fs::write(&role_path, role_toml).expect("local role should be written");
    config.agent_roles.insert(
        LOCAL_ROLE.to_string(),
        AgentRoleConfig {
            description: Some("Runs on the local provider".to_string()),
            config_file: Some(role_path.to_path_buf()),
            nickname_candidates: None,
            lifetime: options.lifetime,
            cwd: None,
        },
    );
}

/// Mounts the root's `spawn_agent` call and the follow-up that consumes its output.
async fn mount_root_spawn(server: &wiremock::MockServer) -> ResponseMock {
    mount_sse_once_match(
        server,
        |request: &wiremock::Request| {
            body_contains(request, ROOT_PROMPT) && !body_contains(request, SPAWN_CALL_ID)
        },
        sse(vec![
            ev_response_created("root-spawn"),
            ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "collaboration",
                "spawn_agent",
                &json!({
                    "message": CHILD_PROMPT,
                    "task_name": "local",
                    "agent_type": LOCAL_ROLE,
                    "fork_turns": "none",
                })
                .to_string(),
            ),
            ev_completed("root-spawn"),
        ]),
    )
    .await;
    mount_sse_once_match(
        server,
        |request: &wiremock::Request| {
            body_contains(request, ROOT_PROMPT)
                && body_contains(request, SPAWN_CALL_ID)
                && !body_contains(request, CHILD_QUESTION)
                && !body_contains(request, CHILD_FINAL_ANSWER)
        },
        sse(vec![
            ev_response_created("root-finished"),
            ev_assistant_message("root-finished-message", "spawn handled"),
            ev_completed("root-finished"),
        ]),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_model_provider_routes_child_to_that_provider() -> Result<()> {
    let root_server = start_mock_server().await;
    let (release_child_initial, child_initial_gate) = oneshot::channel();
    let (release_child_followup, child_followup_gate) = oneshot::channel();
    let captured_local_requests = Arc::new(Mutex::new(Vec::<CapturedLocalRequest>::new()));
    let captured_for_matcher = Arc::clone(&captured_local_requests);
    let (local_server, _completions) = start_routed_streaming_sse_server(
        vec![
            // Route 0: child initial turn on the alternate provider reports a question.
            vec![vec![gated_sse_chunk(
                child_initial_gate,
                vec![
                    ev_response_created("child-initial"),
                    ev_assistant_message("child-initial-message", CHILD_QUESTION),
                    ev_completed("child-initial"),
                ],
            )]],
            // Route 1: child follow-up turn stays on the alternate provider and reports the answer.
            vec![vec![gated_sse_chunk(
                child_followup_gate,
                vec![
                    ev_response_created("child-followup"),
                    ev_assistant_message("child-followup-message", CHILD_FINAL_ANSWER),
                    ev_completed("child-followup"),
                ],
            )]],
        ],
        move |raw_headers, body| {
            let captured = CapturedLocalRequest::from_raw(raw_headers, body);
            let is_child = captured.body_contains_text(CHILD_PROMPT)
                && !captured.body_contains_text(ROOT_PROMPT);
            let is_followup = captured.body_contains_text(FOLLOWUP_PROMPT);
            captured_for_matcher
                .lock()
                .expect("capture lock")
                .push(captured);
            if !is_child {
                None
            } else if is_followup {
                Some(1)
            } else {
                Some(0)
            }
        },
    )
    .await;

    let local_base_url = format!("{}/v1", local_server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::from_api_key(ROOT_API_KEY))
        .with_session_source(SessionSource::Cli)
        .with_config(move |config| {
            configure_local_role(
                config,
                LOCAL_PROVIDER,
                LocalRoleOptions {
                    base_url: Some(local_base_url),
                    bearer_token: Some(LOCAL_BEARER_TOKEN),
                    custom_header: Some((LOCAL_CUSTOM_HEADER, LOCAL_CUSTOM_HEADER_VALUE)),
                    reasoning_effort: Some("low"),
                    lifetime: Some(AgentLifetime::Persistent),
                },
            );
        });
    let test = builder.build_with_auto_env(&root_server).await?;
    let root_thread_id = test.session_configured.thread_id;
    let mut created_threads = test.thread_manager.subscribe_thread_created();

    mount_root_spawn(&root_server).await;

    // Root Wake #1 consumes the child report on the primary provider and sends a follow-up.
    let followup_args = json!({
        "target": "local",
        "message": FOLLOWUP_PROMPT,
    })
    .to_string();
    mount_sse_once_match(
        &root_server,
        |request: &wiremock::Request| {
            body_contains(request, CHILD_QUESTION) && !body_contains(request, FOLLOWUP_CALL_ID)
        },
        sse(vec![
            ev_response_created("root-wake-1"),
            ev_function_call_with_namespace(
                FOLLOWUP_CALL_ID,
                "collaboration",
                "followup_task",
                &followup_args,
            ),
            ev_completed("root-wake-1"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &root_server,
        |request: &wiremock::Request| {
            body_contains(request, FOLLOWUP_CALL_ID) && !body_contains(request, CHILD_FINAL_ANSWER)
        },
        sse(vec![
            ev_response_created("root-wake-1-done"),
            ev_assistant_message("root-wake-1-done-message", "sent followup to local worker"),
            ev_completed("root-wake-1-done"),
        ]),
    )
    .await;

    // Root Wake #2 consumes the child's final report on the primary provider.
    mount_sse_once_match(
        &root_server,
        |request: &wiremock::Request| body_contains(request, CHILD_FINAL_ANSWER),
        sse(vec![
            ev_response_created("root-wake-2"),
            ev_assistant_message("root-wake-2-message", "integrated local worker result"),
            ev_completed("root-wake-2"),
        ]),
    )
    .await;

    // Root finishes its delegating turn before releasing the child's initial report.
    test.submit_text_turn(ROOT_PROMPT).await?;
    let child_thread_id = created_threads.recv().await?;
    let child = test.thread_manager.get_thread(child_thread_id).await?;
    local_server.wait_for_request_count(1).await;
    let _ = release_child_initial.send(());

    // Wait for Root Wake #1 (consumes CHILD_QUESTION, calls followup_task, finishes turn) before
    // releasing the child's follow-up report.
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    local_server.wait_for_request_count(2).await;
    let _ = release_child_followup.send(());

    // Wait for Root Wake #2 (consumes CHILD_FINAL_ANSWER and finishes turn).
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_turn_starts(&test.codex, SETTLE).await;

    let snapshot = child.config_snapshot().await;
    assert_eq!(
        (snapshot.model_provider_id.as_str(), snapshot.model.as_str()),
        (LOCAL_PROVIDER, LOCAL_MODEL)
    );

    let root_requests = received_responses_requests(&root_server).await;
    let local_requests = captured_local_requests
        .lock()
        .expect("capture lock")
        .clone();
    assert_eq!(
        (root_requests.len(), local_requests.len()),
        (5, 2),
        "expected 5 root requests (spawn + 2 wakes) and 2 child requests (initial + followup)"
    );

    // Every root request stays on the primary thread and carries only primary credentials.
    let root_id = root_thread_id.to_string();
    let root_bodies: Vec<Value> = root_requests
        .iter()
        .map(ResponsesRequest::body_json)
        .collect();
    for (index, (request, body)) in root_requests.iter().zip(&root_bodies).enumerate() {
        assert_eq!(
            request_thread_id(body),
            Some(root_id.as_str()),
            "root_server request {index} must belong to the root thread"
        );
        assert_eq!(
            body["prompt_cache_key"],
            json!(root_id),
            "root_server request {index} prompt_cache_key"
        );
        assert_eq!(
            request.header("authorization").as_deref(),
            Some(format!("Bearer {ROOT_API_KEY}").as_str()),
            "root_server request {index} must use primary credentials"
        );
        assert_eq!(
            request.header(LOCAL_CUSTOM_HEADER),
            None,
            "root_server request {index} must not include alternate-provider headers"
        );
    }
    assert_eq!(
        (
            deliveries(&root_bodies, CHILD_QUESTION),
            deliveries(&root_bodies, CHILD_FINAL_ANSWER),
        ),
        (1, 1),
        "root must consume each child report exactly once"
    );

    // Every child request stays on the alternate provider with isolated auth and request fields.
    for (index, request) in local_requests.iter().enumerate() {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {LOCAL_BEARER_TOKEN}").as_str()),
            "local_server request {index} must use the alternate provider bearer token"
        );
        assert_eq!(
            request.header(LOCAL_CUSTOM_HEADER),
            Some(LOCAL_CUSTOM_HEADER_VALUE),
            "local_server request {index} must include alternate provider custom headers"
        );
        assert_eq!(
            request.header("chatgpt-account-id"),
            None,
            "local_server request {index} must not carry root ChatGPT account headers"
        );
        assert_alternate_provider_request_fields(
            request,
            child_thread_id,
            root_thread_id,
            Some("low"),
        );
    }
    assert!(local_requests[0].body_contains_text(CHILD_PROMPT));
    assert!(!local_requests[0].body_contains_text(FOLLOWUP_PROMPT));
    assert!(local_requests[1].body_contains_text(FOLLOWUP_PROMPT));

    let raw_root_requests = root_server.received_requests().await.unwrap_or_default();
    assert_eq!(
        raw_root_requests
            .iter()
            .filter(|request| is_child_request(request))
            .count(),
        0,
        "the child must not call the root provider"
    );
    assert_no_header_contains(&raw_root_requests, LOCAL_BEARER_TOKEN, "root_server");
    assert_no_captured_header_contains(&local_requests, ROOT_API_KEY, "local_server");

    child.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    local_server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_alternate_provider_omits_root_chatgpt_credentials() -> Result<()> {
    let root_server = start_mock_server().await;
    let (release_child, child_gate) = oneshot::channel();
    let captured_local_requests = Arc::new(Mutex::new(Vec::<CapturedLocalRequest>::new()));
    let captured_for_matcher = Arc::clone(&captured_local_requests);
    let (local_server, _completions) = start_routed_streaming_sse_server(
        vec![vec![vec![gated_sse_chunk(
            child_gate,
            vec![
                ev_response_created("child-unauth"),
                ev_assistant_message("child-unauth-message", CHILD_FINAL_ANSWER),
                ev_completed("child-unauth"),
            ],
        )]]],
        move |raw_headers, body| {
            let captured = CapturedLocalRequest::from_raw(raw_headers, body);
            let is_child = captured.body_contains_text(CHILD_PROMPT)
                && !captured.body_contains_text(ROOT_PROMPT);
            captured_for_matcher
                .lock()
                .expect("capture lock")
                .push(captured);
            is_child.then_some(0)
        },
    )
    .await;

    let local_base_url = format!("{}/v1", local_server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_session_source(SessionSource::Cli)
        .with_config(move |config| {
            configure_local_role(
                config,
                LOCAL_PROVIDER,
                LocalRoleOptions {
                    base_url: Some(local_base_url),
                    bearer_token: None,
                    custom_header: None,
                    reasoning_effort: None,
                    lifetime: None,
                },
            );
        });
    let test = builder.build_with_auto_env(&root_server).await?;
    let root_thread_id = test.session_configured.thread_id;
    let mut created_threads = test.thread_manager.subscribe_thread_created();

    mount_root_spawn(&root_server).await;
    mount_sse_once_match(
        &root_server,
        |request: &wiremock::Request| body_contains(request, CHILD_FINAL_ANSWER),
        sse(vec![
            ev_response_created("root-wake"),
            ev_assistant_message("root-wake-message", "consumed unauth worker result"),
            ev_completed("root-wake"),
        ]),
    )
    .await;

    // Root finishes its delegating turn before releasing the child's report.
    test.submit_text_turn(ROOT_PROMPT).await?;
    let child_thread_id = created_threads.recv().await?;
    local_server.wait_for_request_count(1).await;
    let _ = release_child.send(());

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_turn_starts(&test.codex, SETTLE).await;

    let root_requests = received_responses_requests(&root_server).await;
    let local_requests = captured_local_requests
        .lock()
        .expect("capture lock")
        .clone();
    assert_eq!((root_requests.len(), local_requests.len()), (3, 1));

    let root_bodies: Vec<Value> = root_requests
        .iter()
        .map(ResponsesRequest::body_json)
        .collect();
    assert_eq!(deliveries(&root_bodies, CHILD_FINAL_ANSWER), 1);
    for (index, request) in root_requests.iter().enumerate() {
        assert_eq!(
            request.header("authorization").as_deref(),
            Some("Bearer Access Token"),
            "root_server request {index} must carry root ChatGPT bearer token"
        );
        assert_eq!(
            request.header("chatgpt-account-id").as_deref(),
            Some("account_id"),
            "root_server request {index} must carry root ChatGPT account header"
        );
    }

    let child_request = &local_requests[0];
    assert_eq!(
        child_request.header("authorization"),
        None,
        "unauthenticated alternate provider must not receive root Authorization header"
    );
    assert_eq!(
        child_request.header("chatgpt-account-id"),
        None,
        "unauthenticated alternate provider must not receive root ChatGPT account header"
    );
    assert_alternate_provider_request_fields(
        child_request,
        child_thread_id,
        root_thread_id,
        /*expected_reasoning_effort*/ None,
    );

    assert_no_captured_header_contains(&local_requests, "Access Token", "local_server");
    assert_no_captured_header_contains(&local_requests, "account_id", "local_server");

    test.codex.shutdown_and_wait().await?;
    local_server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_with_unknown_model_provider_fails_spawn() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        configure_local_role(
            config,
            "missing-provider",
            LocalRoleOptions {
                base_url: None,
                bearer_token: None,
                custom_header: None,
                reasoning_effort: None,
                lifetime: None,
            },
        );
    });
    let test = builder.build_with_auto_env(&server).await?;

    let root_followup = mount_root_spawn(&server).await;
    test.submit_text_turn(ROOT_PROMPT).await?;

    assert_eq!(
        root_followup.function_call_output_text(SPAWN_CALL_ID),
        Some(format!(
            "agent_type '{LOCAL_ROLE}' references unknown model_provider `missing-provider`; define it under [model_providers] in the root config.toml"
        ))
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
