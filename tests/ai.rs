//! End-to-end integration tests for `laravel::ai`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use laravel::ai::{
    self, Agent, AgentOptions, AnonymousAgent, Approval, Decisions, Event, FailedToolCall, Keep, Message, Middleware,
    Modality, Model, Next, PendingStep, ProviderOptions, ProviderTarget, Prune, ReasoningEffort, ReplayBlock, Reply,
    Schema, StepEvent, StepRequest, StepResponse, StepResult, StepStream, Stop, StoppedBy, TextProvider, Tool,
    ToolChoice, ToolContext, ToolOutput, Tools, Usage,
};
use laravel::broadcast::Channel;
use laravel::config::ai::{Ai, Anthropic, Gemini, LaravelCloud, OpenAi, OpenAiCompatible, ProviderConfig};
use laravel::container::Inject;
use laravel::http::{StatusCode, client};
use laravel::testing::MakesHttpRequests;
use laravel::{Application, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn test_app() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .create()
}

#[derive(Default)]
struct SupportAgent {
    tenant_id: u64,
}

#[ai::agent(model = "claude-sonnet-4-5", max_steps = 8)]
impl Agent for SupportAgent {
    fn instructions(&self) -> String {
        format!("You help customers for tenant {}.", self.tenant_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct TicketTriage {
    /// Priority bucket for the ticket.
    priority: Priority,
    /// Confidence score between 0 and 100.
    #[validate(min = 0, max = 100)]
    confidence: u8,
    /// Short human-readable summary.
    #[validate(min_length = 3, max_length = 120)]
    summary: String,
    /// Optional assignee handle.
    assignee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
enum Priority {
    Low,
    Normal,
    Urgent,
}

#[derive(Default)]
struct TriageAgent;

#[ai::agent]
impl Agent for TriageAgent {
    type Output = TicketTriage;

    fn instructions(&self) -> String {
        "Classify incoming support tickets.".into()
    }
}

#[tokio::test]
async fn default_providers_use_laravel_cloud_for_text_embeddings_and_classification() {
    let default_cfg = Ai::default();
    assert_eq!(default_cfg.default, "laravel-cloud");
    assert_eq!(default_cfg.default_embeddings, "laravel-cloud");
    assert_eq!(default_cfg.default_classification, "laravel-cloud");

    let env_cfg = Ai::from_env(&laravel::config::Env::from_iter([] as [(&str, &str); 0]));
    assert_eq!(env_cfg.default, "laravel-cloud");
    assert_eq!(env_cfg.default_embeddings, "laravel-cloud");
    assert_eq!(env_cfg.default_classification, "laravel-cloud");
}

#[tokio::test]
async fn one_off_prompt_and_agent_fake_assertions() {
    let app = test_app();
    app.scope(async || {
        let fake = ai::fake()
            .reply::<AnonymousAgent>("First reply.")
            .reply::<SupportAgent>("Order #42 ships tomorrow.");

        let one_off = ai::prompt("Say hi").await.unwrap();
        assert_eq!(one_off.output, "First reply.");

        let agent = SupportAgent { tenant_id: 7 };
        let reply = agent.prompt("Where is order #42?").await.unwrap();
        assert_eq!(reply.output, "Order #42 ships tomorrow.");
        assert_eq!(reply.model, "claude-sonnet-4-5");

        fake.assert_prompted_times::<AnonymousAgent>(1);
        fake.assert_prompted_times::<SupportAgent>(1);
        fake.assert_prompted::<SupportAgent>(|p| p.text().contains("#42"));
    })
    .await;
}

#[tokio::test]
async fn fake_prevent_stray_prompts_rejects_unscripted_agents() {
    let app = test_app();
    app.scope(async || {
        let _fake = ai::fake().prevent_stray_prompts();
        let err = SupportAgent::default().prompt("Unexpected").await.unwrap_err();
        assert!(err.to_string().contains("stray"), "unexpected error: {err}");
    })
    .await;
}

#[tokio::test]
async fn structured_output_schema_validation_and_retry_once() {
    let schema = TicketTriage::schema();
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["confidence"]["minimum"], 0);
    assert_eq!(schema["properties"]["confidence"]["maximum"], 100);
    assert_eq!(schema["properties"]["summary"]["minLength"], 3);
    assert_eq!(
        schema["properties"]["priority"]["enum"],
        json!(["low", "normal", "urgent"])
    );
    let required = schema["required"].as_array().unwrap();
    assert!(required.contains(&json!("priority")));
    assert!(required.contains(&json!("confidence")));
    assert!(required.contains(&json!("summary")));
    assert!(!required.contains(&json!("assignee")));

    let app = test_app();
    app.scope(async || {
        // Step 0 returns invalid confidence (250 > max 100); loop retries once and succeeds on step 1...
        let _fake = ai::fake().script::<TriageAgent>([
            Reply::text(r#"{"priority":"urgent","confidence":250,"summary":"Outage"}"#),
            Reply::text(
                "```json\n{\"priority\":\"urgent\",\"confidence\":95,\"summary\":\"Database outage\",\"assignee\":\"oncall\"}\n```",
            ),
        ]);

        let response = TriageAgent.prompt("Prod DB is down").await.unwrap();
        assert_eq!(response.steps.len(), 2);
        assert_eq!(
            response.output,
            TicketTriage {
                priority: Priority::Urgent,
                confidence: 95,
                summary: "Database outage".into(),
                assignee: Some("oncall".into()),
            }
        );

        // When both initial and retry responses are invalid, returns `InvalidOutput`...
        let _fake2 = ai::fake().script::<TriageAgent>([
            Reply::text(r#"{"priority":"urgent","confidence":200,"summary":"x"}"#),
            Reply::text("still not json"),
        ]);
        let err = TriageAgent.prompt("Broken").await.unwrap_err();
        assert!(err.is::<ai::InvalidOutput>(), "expected InvalidOutput, got: {err}");
    })
    .await;
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn a_repaired_answer_stores_one_message_with_usage_from_both_attempts() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("DATABASE_URL", "sqlite::memory:")
        .with_env("DB_MAX_CONNECTIONS", "1")
        .create();

    app.scope(async || {
        mod ai_tables {
            laravel::ai::tables!();
        }
        laravel::db::transaction(async |tx| ai_tables::migrate(tx).await)
            .await
            .unwrap();

        let rejected = r#"{"priority":"urgent","confidence":250,"summary":"Outage"}"#;
        let accepted = r#"{"priority":"urgent","confidence":95,"summary":"Database outage"}"#;
        let _fake = ai::fake().script::<TriageAgent>([
            Reply::text(rejected),
            Reply::text(accepted).with_usage(Usage {
                input_tokens: 30,
                output_tokens: 5,
                ..Usage::default()
            }),
        ]);

        let response = TriageAgent
            .for_user(("users", 1))
            .prompt("Prod DB is down")
            .prepare_step(move |step| async move {
                if step.number == 1 {
                    assert_eq!(step.messages[1].text(), rejected);
                    assert_eq!(step.messages[2].role, ai::Role::User);
                }
                Ok(step)
            })
            .await
            .unwrap();
        assert_eq!(response.steps.len(), 2);
        assert_eq!(response.steps[0].text, rejected);
        assert_eq!(response.steps[1].text, accepted);
        assert_eq!(response.usage, response.steps[0].usage.merge(&response.steps[1].usage));

        #[derive(Debug, laravel::db::FromRow)]
        struct Answer {
            content: String,
            usage: String,
        }
        let answers = laravel::db::table("agent_conversation_messages")
            .filter(laravel::db::col("role").eq("assistant"))
            .get::<Answer>()
            .await
            .unwrap();
        assert_eq!(answers.len(), 1, "{answers:?}");
        assert_eq!(answers[0].content, accepted);
        assert_eq!(
            serde_json::from_str::<Usage>(&answers[0].usage).unwrap(),
            response.usage
        );
        assert_eq!(response.messages.len(), 2);
        assert_eq!(response.messages[1].text(), accepted);
    })
    .await;
}

#[tokio::test]
async fn openai_accepts_null_for_defaulted_fields_and_optional_enums() {
    #[derive(Debug, Serialize, Deserialize, Schema)]
    struct Ticket {
        #[serde(default)]
        tags: Vec<String>,
        priority: Option<Priority>,
    }

    test_app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://openai.test/v1/responses",
                    client::response().json(json!({
                        "output": [{"type": "message", "content": [{
                            "type": "output_text", "text": r#"{"tags":null,"priority":null}"#
                        }]}]
                    })),
                )
                .prevent_stray_requests();

            let response = ai::agent("Classify tickets.")
                .output::<Ticket>()
                .provider(OpenAi::with_api_key("key").base_url("https://openai.test/v1"))
                .prompt("How do I update my card?")
                .await
                .unwrap();

            assert!(response.output.tags.is_empty());
            assert_eq!(response.output.priority, None);
            let body: Value = serde_json::from_slice(http.recorded()[0].0.body()).unwrap();
            assert_eq!(
                body["text"]["format"]["schema"]["properties"]["priority"]["enum"],
                json!(["low", "normal", "urgent", null])
            );
        })
        .await;
}

#[tokio::test]
async fn ad_hoc_agent_with_structured_output() {
    let app = test_app();
    app.scope(async || {
        let _fake = ai::fake().script::<AnonymousAgent<TicketTriage>>([Reply::output(TicketTriage {
            priority: Priority::Normal,
            confidence: 80,
            summary: "Billing question".into(),
            assignee: None,
        })]);

        let response = ai::agent("Classify tickets.")
            .output::<TicketTriage>()
            .prompt("How do I update my card?")
            .await
            .unwrap();
        assert_eq!(response.output.priority, Priority::Normal);
        assert_eq!(response.output.confidence, 80);
    })
    .await;
}

#[tokio::test]
async fn ad_hoc_agent_preserves_tools_across_output() {
    let app = test_app();
    app.scope(async || {
        let fake = ai::fake().script::<AnonymousAgent<TicketTriage>>([
            Reply::call("lookup_ticket", json!({ "id": 7 })),
            Reply::output(TicketTriage {
                priority: Priority::Urgent,
                confidence: 95,
                summary: "Ticket #7 escalated".into(),
                assignee: None,
            }),
        ]);
        let seen_tools = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_tools_hook = Arc::clone(&seen_tools);

        let response = ai::agent("Classify tickets.")
            .tools(ai::tools![ai::tools::web_search()])
            .tool(Tool::dynamic(
                "lookup_ticket",
                "Look up a ticket by ID.",
                json!({ "type": "object", "properties": { "id": { "type": "integer" } } }),
                |_ctx, input| async move { Ok(ToolOutput::text(format!("ticket #{}", input["id"]))) },
            ))
            .output::<TicketTriage>()
            .on_step_start(move |step| {
                let seen = Arc::clone(&seen_tools_hook);
                let names: Vec<String> = step.tools.iter().map(|t| t.name().to_owned()).collect();
                async move {
                    let mut guard = seen.lock().unwrap();
                    if guard.is_empty() {
                        *guard = names;
                    }
                }
            })
            .prompt("Check ticket #7")
            .await
            .unwrap();

        fake.assert_tool_called::<AnonymousAgent<TicketTriage>>("lookup_ticket");
        assert_eq!(*seen_tools.lock().unwrap(), vec!["web_search", "lookup_ticket"]);
        assert_eq!(response.steps[0].tool_results[0].output, ToolOutput::text("ticket #7"));
        assert_eq!(response.output.priority, Priority::Urgent);
    })
    .await;
}

#[derive(Clone)]
struct BillingService {
    prefix: String,
}

#[derive(Default)]
struct OpsAgent {
    tenant: String,
    counter: Arc<AtomicUsize>,
}

/// Look up an order by ID.
#[ai::tool]
async fn lookup_order(
    agent: &OpsAgent,
    billing: Inject<BillingService>,
    ctx: ToolContext,
    /// Order number to inspect.
    #[validate(min = 1)]
    order_id: u64,
    /// Optional note.
    note: Option<String>,
) -> Result<Value> {
    agent.counter.fetch_add(1, Ordering::SeqCst);
    ctx.progress(format!("Checking order {order_id}..."));
    Ok(json!({
        "tenant": agent.tenant,
        "prefix": billing.prefix,
        "order_id": order_id,
        "note": note,
        "step": ctx.step_number,
    }))
}

/// Fail with either a 404 (visible to model) or 500 (masked from model).
#[ai::tool]
async fn flaky_tool(mode: String) -> Result<String> {
    if mode == "client" {
        return Err(laravel::abort_with(404, "Order #999 does not exist."));
    }
    Err(Error::msg("internal postgres password leaked"))
}

/// Runs sequentially so concurrent calls cannot interleave.
#[ai::tool(sequential)]
async fn sequential_counter(agent: &OpsAgent, label: String) -> Result<String> {
    let n = agent.counter.fetch_add(1, Ordering::SeqCst);
    Ok(format!("{label}:{n}"))
}

#[ai::agent]
impl Agent for OpsAgent {
    fn instructions(&self) -> String {
        "Operate customer orders.".into()
    }

    fn tools(&self) -> Tools<Self> {
        ai::tools![lookup_order, flaky_tool, sequential_counter]
    }
}

#[tokio::test]
async fn tool_binding_injection_safe_errors_and_direct_call() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_services(|app| {
            app.instance(BillingService { prefix: "INV".into() });
        })
        .create();

    app.scope(async || {
        let agent = OpsAgent {
            tenant: "acme".into(),
            counter: Arc::new(AtomicUsize::new(0)),
        };

        let direct = lookup_order(
            &agent,
            Inject::from(Arc::new(BillingService {
                prefix: "DIRECT".into(),
            })),
            ToolContext::default(),
            42,
            Some("rush".into()),
        )
        .await
        .unwrap();
        assert_eq!(direct["tenant"], "acme");
        assert_eq!(direct["prefix"], "DIRECT");
        assert_eq!(direct["order_id"], 42);

        let fake = ai::fake().script::<OpsAgent>([
            Reply::calls(vec![
                ("lookup_order".into(), json!({ "order_id": 7 })),
                ("flaky_tool".into(), json!({ "mode": "client" })),
                ("flaky_tool".into(), json!({ "mode": "server" })),
            ]),
            Reply::text("Checked order 7 and handled errors."),
        ]);

        let response = agent.prompt("Check order 7").await.unwrap();
        assert_eq!(response.output, "Checked order 7 and handled errors.");
        assert_eq!(response.steps.len(), 2);

        let results = &response.steps[0].tool_results;
        assert_eq!(results.len(), 3);
        assert!(!results[0].failed);
        assert!(results[0].output.as_text().contains("\"prefix\":\"INV\""));
        // 4xx message is shown to the model...
        assert!(results[1].failed);
        assert_eq!(results[1].output.as_text(), "Order #999 does not exist.");
        // 5xx internal error is masked from the model...
        assert!(results[2].failed);
        assert_eq!(results[2].output.as_text(), "The tool call failed.");

        fake.assert_tool_called::<OpsAgent>("lookup_order");
        fake.assert_tool_called::<OpsAgent>("flaky_tool");
    })
    .await;
}

#[tokio::test]
async fn tool_choice_auto_releases_after_step_zero_and_repair_works() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_services(|s| {
            s.instance(BillingService { prefix: "B".into() });
        })
        .create();

    app.scope(async || {
        let seen_choices = Arc::new(std::sync::Mutex::new(Vec::<Option<ToolChoice>>::new()));
        let seen_clone = Arc::clone(&seen_choices);

        let _fake = ai::fake().script::<OpsAgent>([
            Reply::call("lokuup_order", json!({ "order_id": 10 })),
            Reply::text("Repaired and done."),
        ]);

        let agent = OpsAgent {
            tenant: "acme".into(),
            counter: Arc::new(AtomicUsize::new(0)),
        };

        let response = agent
            .prompt("Check order 10")
            .tool_choice(ToolChoice::Required)
            .prepare_step(move |step| {
                seen_clone.lock().unwrap().push(step.tool_choice.clone());
                async move { Ok(step) }
            })
            .repair_tool_call(|failed: FailedToolCall| async move {
                if failed.tool_call.name == "lokuup_order" {
                    let mut fixed = failed.tool_call;
                    fixed.name = "lookup_order".into();
                    return Ok(Some(fixed));
                }
                Ok(None)
            })
            .await
            .unwrap();

        assert_eq!(response.output, "Repaired and done.");
        let recorded = seen_choices.lock().unwrap();
        assert_eq!(recorded.as_slice(), &[Some(ToolChoice::Required), None]);
    })
    .await;
}

#[tokio::test]
async fn client_tool_without_execute_pauses_loop() {
    let app = test_app();
    app.scope(async || {
        let _fake = ai::fake().script::<AnonymousAgent>([Reply::call("open_modal", json!({ "title": "Confirm" }))]);

        let client_tool = Tool::client(
            "open_modal",
            "Open a confirmation modal in the browser.",
            json!({ "type": "object", "properties": { "title": { "type": "string" } } }),
        );

        let response = ai::agent("Use client tools.")
            .tools(Tools::new().with(client_tool))
            .prompt("Ask user to confirm")
            .await
            .unwrap();

        assert_eq!(response.stopped_by, StoppedBy::ToolWithoutExecute);
        assert_eq!(response.steps.len(), 1);
        assert_eq!(response.steps[0].tool_calls[0].name, "open_modal");
    })
    .await;
}

/// Wait on something slow.
#[ai::tool]
async fn wait_a_moment() -> Result<String> {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    Ok("Done.".into())
}

#[tokio::test(start_paused = true)]
async fn other_tasks_stay_out_of_a_waiting_agents_spans() {
    let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry());

    test_app()
        .scope(async || {
            let _fake =
                ai::fake().script::<AnonymousAgent>([Reply::call("wait_a_moment", json!({})), Reply::text("Done.")]);
            let run = ai::agent("Help.")
                .prompt("Hi")
                .tool(wait_a_moment::tool())
                .into_future();
            let other_task = async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                tracing::Span::current().metadata().map(|span| span.name())
            };

            let (response, span) = tokio::join!(run, other_task);

            response.unwrap();
            assert_eq!(span, None);
        })
        .await;
}

#[tokio::test]
async fn streamed_agent_spans_inherit_parent_span() {
    use tracing::Instrument as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::registry::LookupSpan;

    #[derive(Debug)]
    struct RecordedSpan {
        name: String,
        parent: Option<String>,
    }

    #[derive(Clone, Default)]
    struct RecordedSpans(Arc<std::sync::Mutex<Vec<RecordedSpan>>>);

    impl<S> tracing_subscriber::Layer<S> for RecordedSpans
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let parent = attrs
                .parent()
                .and_then(|id| ctx.span(id))
                .or_else(|| (!attrs.is_root()).then(|| ctx.lookup_current()).flatten())
                .map(|span| span.name().to_owned());

            self.0.lock().unwrap().push(RecordedSpan {
                name: attrs.metadata().name().to_owned(),
                parent,
            });
        }
    }

    let recorded = RecordedSpans::default();
    let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry().with(recorded.clone()));

    test_app()
        .scope(async || {
            let _fake = ai::fake().script::<AnonymousAgent>([Reply::text("Done.")]);

            async {
                ai::agent("Help.").prompt("Hi").stream().finish().await.unwrap();
            }
            .instrument(tracing::info_span!("parent_request"))
            .await;
        })
        .await;

    let spans = recorded.0.lock().unwrap();
    assert!(
        spans
            .iter()
            .any(|span| span.name == "ai.prompt" && span.parent.as_deref() == Some("parent_request")),
        "expected ai.prompt to inherit parent_request span, saw: {spans:?}"
    );
}

struct ShortCircuitCache {
    cached_reply: String,
    completed: Arc<AtomicUsize>,
}

impl Middleware for ShortCircuitCache {
    async fn handle(&self, step: PendingStep, next: Next) -> Result<StepResult> {
        if step.number == 0 && !self.cached_reply.is_empty() {
            let mut resp = StepResponse::text(self.cached_reply.clone(), &step.provider, &step.model);
            resp.usage = Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            };
            let completed = Arc::clone(&self.completed);
            return Ok(StepResult::respond(resp).on_complete(move |_| {
                completed.fetch_add(1, Ordering::SeqCst);
            }));
        }
        next.run(step).await
    }
}

struct HaltOnStepOne;

impl Middleware for HaltOnStepOne {
    async fn handle(&self, step: PendingStep, next: Next) -> Result<StepResult> {
        if step.number >= 1 {
            return Ok(StepResult::stop());
        }
        next.run(step).await
    }
}

#[tokio::test]
async fn step_middleware_respond_stop_and_prepare_step_replace_history() {
    let app = test_app();
    app.scope(async || {
        // 1. Short-circuit cache middleware avoids calling provider and fires on_complete...
        let completed = Arc::new(AtomicUsize::new(0));
        let _fake = ai::fake().script::<AnonymousAgent>([Reply::text("SHOULD NOT BE CALLED")]);
        let response = ai::prompt("Cached question")
            .middleware(ai::middleware![ShortCircuitCache {
                cached_reply: "From cache!".into(),
                completed: Arc::clone(&completed),
            }])
            .await
            .unwrap();
        assert_eq!(response.output, "From cache!");
        assert_eq!(completed.load(Ordering::SeqCst), 1);

        // 2. Halt middleware stops loop cleanly with `StoppedBy::Middleware`...
        let _fake = ai::fake().script::<AnonymousAgent>([
            Reply::call("echo", json!({ "text": "hi" })),
            Reply::text("Never reached"),
        ]);
        let echo = Tool::dynamic(
            "echo",
            "Echo text.",
            json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
            |_ctx, args| async move { Ok(ToolOutput::Text(args["text"].as_str().unwrap_or("").into())) },
        );
        let halted = ai::agent("Test halting.")
            .tools(Tools::new().with(echo))
            .middleware(ai::middleware![HaltOnStepOne])
            .prompt("Run echo")
            .await
            .unwrap();
        assert_eq!(halted.stopped_by, StoppedBy::Middleware);
        assert_eq!(halted.steps.len(), 1);

        // 3. `prepare_step` dynamically swaps model and carries forward `replace_history`...
        let echo2 = Tool::dynamic(
            "echo",
            "Echo text.",
            json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
            |_ctx, args| async move { Ok(ToolOutput::Text(args["text"].as_str().unwrap_or("").into())) },
        );
        let _fake = ai::fake().script::<AnonymousAgent>([
            Reply::call("echo", json!({ "text": "one" })),
            Reply::text("Done with upgraded model."),
        ]);
        let upgraded = ai::agent("Test prepare_step.")
            .tools(Tools::new().with(echo2))
            .prepare_step(|mut step| async move {
                if step.number >= 1 {
                    step = step.with_model("claude-opus-4-6");
                    let pruned = ai::prune_messages(&step.messages, &Prune::default().tool_calls(Keep::None));
                    step = step.replace_history(pruned);
                }
                Ok(step)
            })
            .prompt("Start")
            .await
            .unwrap();
        assert_eq!(upgraded.model, "claude-opus-4-6");
        assert_eq!(upgraded.output, "Done with upgraded model.");
        assert!(upgraded.messages.iter().all(|m| m.tool_calls().next().is_none()));
    })
    .await;
}

#[tokio::test]
async fn declarative_stop_conditions_set_stopped_by() {
    let app = test_app();
    app.scope(async || {
        let echo = Tool::dynamic(
            "done_tool",
            "Signal completion.",
            json!({ "type": "object" }),
            |_ctx, _args| async move { Ok(ToolOutput::Text("finished".into())) },
        );

        let _fake = ai::fake().script::<AnonymousAgent>([
            Reply::call("done_tool", json!({})),
            Reply::text("Should not run step 1"),
        ]);

        let response = ai::agent("Stop on tool.")
            .tools(Tools::new().with(echo))
            .stop_when([Stop::on_tool_call("done_tool")])
            .prompt("Go")
            .await
            .unwrap();

        assert_eq!(response.stopped_by, StoppedBy::StopCondition);
        assert_eq!(response.steps.len(), 1);
    })
    .await;
}

#[derive(Default)]
struct RefundAgent {
    threshold_cents: u64,
    refunded: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
}

/// Issue a customer refund.
#[ai::tool(approve = needs_refund_approval)]
async fn issue_refund(agent: &RefundAgent, order_id: u64, amount_cents: u64) -> Result<String> {
    agent.refunded.lock().unwrap().push((order_id, amount_cents));
    Ok(format!("Refunded {amount_cents} cents for order #{order_id}."))
}

fn needs_refund_approval(agent: &RefundAgent, order_id: &u64, amount_cents: &u64) -> Option<Approval> {
    (*amount_cents > agent.threshold_cents).then(|| {
        Approval::required(format!(
            "Refund of ${:.2} on order #{order_id} requires approval",
            *amount_cents as f64 / 100.0
        ))
    })
}

#[ai::agent]
impl Agent for RefundAgent {
    fn instructions(&self) -> String {
        "Handle refunds.".into()
    }

    fn tools(&self) -> Tools<Self> {
        ai::tools![issue_refund]
    }
}

#[tokio::test]
async fn tool_approvals_pause_edit_reject_and_mismatch() {
    let app = test_app();
    app.scope(async || {
        let refunded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let make_agent = || RefundAgent {
            threshold_cents: 5_000,
            refunded: Arc::clone(&refunded),
        };

        // Turn 1: model requests $120 refund -> pauses for approval!
        let _fake = ai::fake().script::<RefundAgent>([Reply::call(
            "issue_refund",
            json!({ "order_id": 42, "amount_cents": 12_000 }),
        )]);
        let paused = make_agent().prompt("Refund $120 on order #42").await.unwrap();
        assert_eq!(paused.stopped_by, StoppedBy::Approval);
        assert!(paused.is_awaiting_approval());
        assert_eq!(paused.pending_approvals.len(), 1);
        let call_id = paused.pending_approvals[0].id.clone();
        assert!(
            paused.pending_approvals[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("$120.00")
        );
        assert!(refunded.lock().unwrap().is_empty());

        // Stale/wrong approval ID fails with 409 ApprovalMismatch...
        let err = make_agent()
            .resume_approvals(paused.messages.clone(), Decisions::approve("wrong_id"))
            .await
            .unwrap_err();
        assert!(err.is::<ai::ApprovalMismatch>());
        assert_eq!(err.status(), StatusCode::CONFLICT);

        // Turn 2: operator approves with EDITED amount ($50)...
        let _fake = ai::fake().script::<RefundAgent>([Reply::text("Issued the edited $50 refund.")]);
        let resumed = make_agent()
            .resume_approvals(
                paused.messages.clone(),
                Decisions::edit(&call_id, json!({ "order_id": 42, "amount_cents": 5_000 })),
            )
            .await
            .unwrap();
        assert_eq!(resumed.stopped_by, StoppedBy::Model);
        assert_eq!(resumed.output, "Issued the edited $50 refund.");
        assert_eq!(*refunded.lock().unwrap(), vec![(42, 5_000)]);

        // Bare rejection stops cleanly without invoking the model again...
        let _fake = ai::fake().prevent_stray_prompts();
        let rejected = make_agent()
            .resume_approvals(paused.messages, Decisions::reject_all(""))
            .await
            .unwrap();
        assert_eq!(rejected.stopped_by, StoppedBy::Model);
        assert!(
            rejected
                .messages
                .last()
                .unwrap()
                .tool_results_iter()
                .next()
                .unwrap()
                .denied
        );
    })
    .await;
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn answering_a_tool_approval_completes_the_paused_assistant_message() -> Result<()> {
    use laravel::db;

    mod tables {
        laravel::ai::tables!();
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("DATABASE_URL", "sqlite::memory:"), ("DB_MAX_CONNECTIONS", "1")])
        .create();

    app.scope(async || {
        db::transaction(async |tx| tables::migrate(tx).await).await?;
        let billing = || RefundAgent::default().for_user(("users", 1));

        for decision in [
            Decisions::approve_all(),
            Decisions::reject_all("No."),
            Decisions::reject_all(""),
        ] {
            let _fake = ai::fake()
                .script::<RefundAgent>([Reply::call(
                    "issue_refund",
                    json!({ "order_id": 42, "amount_cents": 12_000 }),
                )])
                .reply::<RefundAgent>("Done.");
            let paused = billing().prompt("Refund order #42").await?;
            let conversation = paused.conversation_id.unwrap();
            let assistant = db::table("agent_conversation_messages")
                .filter(db::col("conversation_id").eq(conversation.as_str()))
                .filter(db::col("role").eq("assistant"))
                .order_by(db::col("id").asc());

            assert_eq!(
                assistant.value::<String>("status").await?.as_deref(),
                Some("awaiting_approval")
            );
            billing().resume(&conversation).approvals(decision).await?;
            assert_eq!(assistant.value::<String>("status").await?.as_deref(), Some("completed"));
        }

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_new_message_denies_the_tool_calls_waiting_for_approval() {
    use laravel::config::database::ConnectionConfig;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "anthropic",
                Anthropic {
                    api_key: Some("sk-ant-test".into()),
                    base_url: "https://api.anthropic.test/v1".into(),
                    ..Default::default()
                },
            );
            config.set(ai_cfg);
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        let refund = json!({ "order_id": 42, "amount_cents": 12_000 });
        let tool_use = json!({ "type": "tool_use", "id": "toolu_1", "name": "issue_refund", "input": refund });
        let reply = |content: Value, stop_reason: &str| {
            client::response().json(json!({
                "id": "msg_1",
                "model": "claude-sonnet-4-5",
                "content": [content],
                "stop_reason": stop_reason,
                "usage": { "input_tokens": 10, "output_tokens": 5 }
            }))
        };
        let http_fake = client::fake()
            .with(
                "https://api.anthropic.test/v1/messages",
                client::sequence()
                    .push(reply(tool_use.clone(), "tool_use"))
                    .push(reply(json!({ "type": "text", "text": "It shipped." }), "end_turn")),
            )
            .prevent_stray_requests();

        let refunded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let billing = || {
            RefundAgent {
                threshold_cents: 5_000,
                refunded: Arc::clone(&refunded),
            }
            .for_user(("users", 1))
        };

        let paused = billing()
            .prompt("Refund $120 on order #42")
            .provider("anthropic")
            .await
            .unwrap();
        assert!(paused.is_awaiting_approval());
        let conversation = paused.conversation_id.unwrap();

        billing()
            .resume(&conversation)
            .prompt("Wait. Did it ship?")
            .provider("anthropic")
            .await
            .unwrap();

        let body: Value = serde_json::from_slice(http_fake.sent()[1].body()).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "Refund $120 on order #42" }] },
                { "role": "assistant", "content": [tool_use] },
                { "role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "content": "The user sent a new message instead of responding to this tool call.",
                    "is_error": true
                }] },
                { "role": "user", "content": [{ "type": "text", "text": "Wait. Did it ship?" }] }
            ])
        );

        // Approving the denied call afterwards fails without issuing the refund...
        let error = billing()
            .resume(&conversation)
            .approvals(Decisions::approve("toolu_1"))
            .provider("anthropic")
            .await
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::CONFLICT);
        assert!(refunded.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn ag_ui_streams_report_one_thread_and_run_from_start_to_finish() {
    use laravel::config::database::ConnectionConfig;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                let refund = || RefundAgent::default().for_user(("users", 1)).prompt("Refund order #42");
                route.get("/conversation", async move || refund().stream().ag_ui());
                route.get("/client", async move || {
                    refund().stream().ag_ui().thread_id("thread-1").run_id("run-1")
                });
            });
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        let approval = || {
            [Reply::call(
                "issue_refund",
                json!({ "order_id": 42, "amount_cents": 12_000 }),
            )]
        };
        let _fake = ai::fake()
            .script::<RefundAgent>(approval())
            .reply::<RefundAgent>("Refunded.")
            .script::<RefundAgent>(approval())
            .reply::<RefundAgent>("Refunded.");

        for outcome in [json!("interrupt"), Value::Null] {
            let (started, finished) = ag_ui_run(&app.get("/conversation").await.text());
            let is_conversation = laravel::db::table("agent_conversations")
                .filter(laravel::db::col("id").eq(started["threadId"].as_str().unwrap()))
                .exists()
                .await
                .unwrap();
            assert!(is_conversation, "RUN_STARTED: {started}");
            assert_eq!(finished["threadId"], started["threadId"]);
            assert_eq!(finished["runId"], started["runId"]);
            assert_eq!(finished["outcome"]["type"], outcome);
        }

        for outcome in [json!("interrupt"), Value::Null] {
            let (started, finished) = ag_ui_run(&app.get("/client").await.text());
            for frame in [&started, &finished] {
                assert_eq!(frame["threadId"], "thread-1");
                assert_eq!(frame["runId"], "run-1");
            }
            assert_eq!(finished["outcome"]["type"], outcome);
        }
    })
    .await;
}

/// The `RUN_STARTED` and `RUN_FINISHED` frames of an AG-UI response body.
fn ag_ui_run(body: &str) -> (Value, Value) {
    let frame = |kind: &str| {
        body.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
            .find(|frame| frame["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} frame: {body}"))
    };
    (frame("RUN_STARTED"), frame("RUN_FINISHED"))
}

#[tokio::test]
async fn repaired_tool_call_pauses_for_approval_and_resumes_with_the_repaired_arguments() {
    let app = test_app();
    app.scope(async || {
        let refunded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let make_agent = || RefundAgent {
            threshold_cents: 5_000,
            refunded: Arc::clone(&refunded),
        };

        let _fake = ai::fake().script::<RefundAgent>([Reply::call(
            "issue_refund",
            json!({ "order_id": 42, "amount_cents": "12000" }),
        )]);
        let paused = make_agent()
            .prompt("Refund $120 on order #42")
            .repair_tool_call(|failed| async move {
                let mut fixed = failed.tool_call;
                fixed.arguments["amount_cents"] = json!(12_000);
                Ok(Some(fixed))
            })
            .await
            .unwrap();

        assert_eq!(paused.stopped_by, StoppedBy::Approval);
        assert_eq!(
            paused.pending_approvals[0].arguments,
            json!({ "order_id": 42, "amount_cents": 12_000 })
        );
        assert!(refunded.lock().unwrap().is_empty());

        let _fake = ai::fake().script::<RefundAgent>([Reply::text("Refunded.")]);
        make_agent()
            .resume_approvals(paused.messages, Decisions::approve_all())
            .await
            .unwrap();
        assert_eq!(*refunded.lock().unwrap(), vec![(42, 12_000)]);
    })
    .await;
}

/// Refund the customer's latest order, in full when no amount is given.
#[ai::tool(approve = needs_latest_refund_approval)]
async fn refund_latest_order(amount_cents: Option<u64>) -> Result<String> {
    Ok(format!("Refunded {amount_cents:?}"))
}

fn needs_latest_refund_approval(amount_cents: &Option<u64>) -> bool {
    amount_cents.is_some_and(|cents| cents > 5_000)
}

#[tokio::test]
async fn unparsed_arguments_are_repaired_before_approval_when_no_parameter_is_required() {
    let app = test_app();
    app.scope(async || {
        let dynamic = Tool::dynamic(
            "refund_dynamic",
            "Refund the latest order.",
            json!({ "type": "object", "properties": { "amount_cents": { "type": "integer" } } }),
            |_ctx, args| async move { Ok(ToolOutput::Text(format!("Refunded {args}"))) },
        )
        .require_approval_when(|_agent, args| {
            (args["amount_cents"].as_u64() > Some(5_000)).then(|| Approval::required(None))
        });

        for tool in [dynamic, refund_latest_order::tool()] {
            let _fake = ai::fake().script::<AnonymousAgent>([
                Reply::call(tool.name(), json!("{\"amount_cents\": 12000")),
                Reply::text("Refunded."),
            ]);
            let paused = ai::agent("Handle refunds.")
                .tool(tool)
                .prompt("Refund $120")
                .repair_tool_call(|failed| async move {
                    let mut fixed = failed.tool_call;
                    let raw = fixed.arguments.as_str().unwrap();
                    fixed.arguments = serde_json::from_str(&format!("{raw}}}"))?;
                    Ok(Some(fixed))
                })
                .await
                .unwrap();

            assert_eq!(paused.stopped_by, StoppedBy::Approval);
            assert_eq!(paused.pending_approvals[0].arguments, json!({ "amount_cents": 12_000 }));
        }
    })
    .await;
}

#[tokio::test]
async fn live_steering_delivers_queued_followup_task() {
    let app = test_app();
    app.scope(async || {
        let (steering, handle) = ai::steering();
        let queued = handle.queue("Also summarize in French.");
        let _fake =
            ai::fake().script::<AnonymousAgent>([Reply::text("English summary."), Reply::text("Résumé en français.")]);

        let response = ai::prompt("Summarize this.").steering(steering).await.unwrap();

        assert_eq!(response.steps.len(), 2);
        assert_eq!(response.output, "Résumé en français.");
        assert_eq!(queued.await, ai::SteeringOutcome::Delivered { step_number: 1 });
    })
    .await;
}

#[tokio::test]
async fn streaming_events_sse_vercel_ag_ui_and_broadcast() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/sse", async || ai::prompt("Hi").stream());
                route.get("/vercel", async || ai::prompt("Hi").stream().vercel());
                route.get("/agui", async || ai::prompt("Hi").stream().ag_ui());
            });
        })
        .create();

    app.scope(async || {
        // 1. Direct Rust stream consumption + `on_finish`...
        let finished_text = Arc::new(std::sync::Mutex::new(String::new()));
        let finished_clone = Arc::clone(&finished_text);

        let _fake = ai::fake().script::<AnonymousAgent>([Reply::text("Hello streamed world!")]);
        let mut stream = ai::prompt("Hi").stream().on_finish(move |resp| {
            let finished_clone = Arc::clone(&finished_clone);
            async move {
                *finished_clone.lock().unwrap() = resp.output;
                Ok(())
            }
        });

        let mut deltas = String::new();
        while let Some(event) = stream.next().await {
            if let Event::TextDelta { delta, .. } = event.unwrap() {
                deltas.push_str(&delta);
            }
        }
        assert_eq!(deltas, "Hello streamed world!");

        // 2. Broadcast stream events to a channel...
        let broadcast_fake = laravel::broadcast::fake();
        let _fake = ai::fake().script::<AnonymousAgent>([Reply::text("Live broadcast")]);
        let resp = ai::prompt("Go")
            .broadcast(Channel::private("chat.42").unwrap())
            .await
            .unwrap();
        assert_eq!(resp.output, "Live broadcast");
        assert!(!broadcast_fake.broadcast_named("text_delta").is_empty());
    })
    .await;

    // 3. HTTP SSE endpoints (Laravel default, Vercel AI SDK v1, AG-UI)...
    app.scope(async || {
        let _fake = ai::fake()
            .reply::<AnonymousAgent>("Laravel SSE")
            .reply::<AnonymousAgent>("Vercel stream")
            .reply::<AnonymousAgent>("AG-UI stream");

        let sse_res = app.get("/sse").await;
        sse_res.assert_ok();
        let sse_body = sse_res.text();
        assert!(sse_body.contains("event: text_delta"), "body: {sse_body}");
        assert!(sse_body.contains("Laravel SSE"), "body: {sse_body}");

        let vercel_res = app.get("/vercel").await;
        vercel_res.assert_ok();
        vercel_res.assert_header("x-vercel-ai-ui-message-stream", "v1");
        let vercel_body = vercel_res.text();
        assert!(vercel_body.contains("\"type\":\"text-delta\""), "body: {vercel_body}");
        assert!(vercel_body.contains("Vercel stream"), "body: {vercel_body}");
        assert!(vercel_body.contains("data: [DONE]"), "body: {vercel_body}");

        let agui_res = app.get("/agui").await;
        agui_res.assert_ok();
        let agui_body = agui_res.text();
        assert!(agui_body.contains("RUN_STARTED"), "body: {agui_body}");
        assert!(agui_body.contains("TEXT_MESSAGE_CONTENT"), "body: {agui_body}");
        assert!(agui_body.contains("AG-UI stream"), "body: {agui_body}");
        assert!(agui_body.contains("RUN_FINISHED"), "body: {agui_body}");
    })
    .await;
}

#[tokio::test]
async fn anthropic_wire_adapter_sends_expected_request_and_parses_json_and_sse() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            let anthropic = Anthropic {
                api_key: Some("sk-ant-test".into()),
                base_url: "https://api.anthropic.test/v1".into(),
                ..Default::default()
            };
            ai_cfg.add_provider("anthropic", anthropic);
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let json_payload = json!({
            "id": "msg_1",
            "model": "claude-sonnet-4-5",
            "content": [{ "type": "text", "text": "Hello from Anthropic JSON!" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 12, "output_tokens": 4 }
        });
        let sse_payload = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello from Anthropic SSE!\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let http_fake = client::fake()
            .with(
                "https://api.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().json(&json_payload))
                    .push(client::response().body(sse_payload)),
            )
            .prevent_stray_requests();

        let response = ai::agent("Be helpful.")
            .provider("anthropic")
            .prompt("Say hi")
            .await
            .unwrap();
        assert_eq!(response.output, "Hello from Anthropic JSON!");
        assert_eq!(response.usage.input_tokens, 12);
        assert_eq!(response.usage.output_tokens, 4);

        let streamed = ai::agent("Be helpful.")
            .provider("anthropic")
            .prompt("Stream hi")
            .stream()
            .finish()
            .await
            .unwrap();
        assert_eq!(streamed.output, "Hello from Anthropic SSE!");
        assert_eq!(streamed.usage.input_tokens, 10);
        assert_eq!(streamed.usage.output_tokens, 5);

        let sent = http_fake.sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].header("x-api-key"), Some("sk-ant-test"));
        assert_eq!(sent[0].header("anthropic-version"), Some("2023-06-01"));
    })
    .await;
}

fn anthropic_reply(stop_reason: &str, content: &Value) -> client::FakeResponse {
    client::response().json(json!({ "id": "msg_1", "model": "m", "stop_reason": stop_reason, "content": content }))
}

fn anthropic_streamed_reply(stop_reason: &str, content: &Value) -> client::FakeResponse {
    let mut events = Vec::new();
    for (index, block) in content.as_array().unwrap().iter().enumerate() {
        let mut start = block.clone();
        let mut deltas = Vec::new();
        match block["type"].as_str().unwrap() {
            "text" => {
                start = json!({ "type": "text", "text": "" });
                deltas.push(json!({ "type": "text_delta", "text": block["text"] }));
                for citation in block["citations"].as_array().into_iter().flatten() {
                    deltas.push(json!({ "type": "citations_delta", "citation": citation }));
                }
            }
            "tool_use" | "server_tool_use" => {
                start["input"] = json!({});
                deltas.push(json!({ "type": "input_json_delta", "partial_json": block["input"].to_string() }));
            }
            _ => {}
        }
        events.push(json!({ "type": "content_block_start", "index": index, "content_block": start }));
        for delta in deltas {
            events.push(json!({ "type": "content_block_delta", "index": index, "delta": delta }));
        }
        events.push(json!({ "type": "content_block_stop", "index": index }));
    }
    events.push(json!({ "type": "message_delta", "delta": { "stop_reason": stop_reason } }));
    events.push(json!({ "type": "message_stop" }));
    let frames: Vec<String> = events.iter().map(|event| format!("data: {event}\n\n")).collect();
    client::response().body(frames.concat())
}

#[ai::tool]
async fn save_note(text: String) -> Result<String> {
    Ok(format!("Saved: {text}"))
}

#[tokio::test]
async fn anthropic_turns_with_web_searches_go_back_unchanged() {
    let search = |id: &str| json!({ "type": "server_tool_use", "id": id, "name": "web_search", "input": { "query": "Tulsa tax rate" } });
    let results = |id: &str| {
        json!({
            "type": "web_search_tool_result", "tool_use_id": id,
            "content": [{ "type": "web_search_result", "url": "https://example.com/tulsa", "title": "Tulsa", "encrypted_content": "EqgfCioIARgB", "page_age": null }]
        })
    };
    let paused = json!([search("srvtoolu_1"), results("srvtoolu_1")]);
    let calls_tool = json!([
        { "type": "text", "text": "The rate is " },
        { "type": "text", "text": "8.5%.", "citations": [{ "type": "web_search_result_location", "url": "https://example.com/tulsa", "title": "Tulsa", "encrypted_index": "Eo8B", "cited_text": "8.5%" }] },
        search("srvtoolu_2"),
        { "type": "tool_use", "id": "toolu_1", "name": "save_note", "input": { "text": "8.5%" } }
    ]);
    let done = json!([results("srvtoolu_2"), { "type": "text", "text": "Done." }]);

    test_app()
        .scope(async || {
            for streaming in [false, true] {
                let reply = if streaming {
                    anthropic_streamed_reply
                } else {
                    anthropic_reply
                };
                let replies = client::sequence()
                    .push(reply("pause_turn", &paused))
                    .push(reply("tool_use", &calls_tool))
                    .push(reply("end_turn", &done));
                let http = client::fake().with("*", replies).prevent_stray_requests();

                let pending = ai::prompt("Find the tax rate in Tulsa.")
                    .provider(Anthropic::with_api_key("key").default_model("m"))
                    .tool(ai::tools::web_search())
                    .tool(save_note::tool())
                    .prepare_step(|step| async move {
                        let pruned =
                            ai::prune_messages(&step.messages, &Prune::new().tool_calls(Keep::LastMessages(4)));
                        Ok(step.replace_history(pruned))
                    });
                let response: ai::Response = if streaming {
                    pending.stream().finish().await
                } else {
                    pending.await
                }
                .unwrap();

                assert_eq!(response.output, "Done.");
                let last: Value = serde_json::from_slice(http.sent()[2].body()).unwrap();
                assert_eq!(last["messages"][1], json!({ "role": "assistant", "content": paused }));
                assert_eq!(
                    last["messages"][2],
                    json!({ "role": "assistant", "content": calls_tool })
                );
                assert_eq!(last["messages"][3]["content"][0]["tool_use_id"], "toolu_1");
            }
        })
        .await;
}

#[tokio::test]
async fn anthropic_leaves_out_searches_that_can_no_longer_be_answered() {
    let search =
        json!({ "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "Tulsa" } });
    let results = json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [] });
    let looking = json!({ "type": "text", "text": "I'll look." });
    let done = json!({ "type": "text", "text": "Done." });

    test_app()
        .scope(async || {
            let replies = client::sequence()
                .push(anthropic_reply("pause_turn", &json!([looking, search])))
                .push(anthropic_reply("end_turn", &json!([done])))
                .push(anthropic_reply("end_turn", &json!([done])));
            let http = client::fake().with("*", replies).prevent_stray_requests();
            let prompt = |text: &str| {
                ai::prompt(text)
                    .provider(Anthropic::with_api_key("key").default_model("m"))
                    .tool(ai::tools::web_search())
            };

            // The step limit ends the turn before the search runs...
            let paused: ai::Response = prompt("Find the tax rate.").max_steps(1).await.unwrap();
            let _: ai::Response = prompt("Never mind.").messages(paused.messages).await.unwrap();

            // The search was trimmed from the history, but its results weren't...
            let mut trimmed = Message::assistant("Done.");
            trimmed.replay_blocks = vec![ReplayBlock::new(results), ReplayBlock::new(done.clone())];
            let _: ai::Response = prompt("Thanks.").messages(vec![trimmed]).await.unwrap();

            let sent = |index: usize| serde_json::from_slice::<Value>(http.sent()[index].body()).unwrap();
            assert_eq!(sent(1)["messages"][1]["content"], json!([looking]));
            assert_eq!(sent(2)["messages"][0]["content"], json!([done]));
        })
        .await;
}

#[tokio::test]
async fn anthropic_sends_configured_headers_and_replays_fallback_blocks() {
    let app = test_app();

    app.scope(async || {
        let fallback = json!({
            "type": "fallback",
            "from": { "model": "claude-fable-5" },
            "to": { "model": "claude-opus-4-8" },
            "trigger": { "type": "refusal", "category": "cyber" }
        });
        let http_fake = client::fake()
            .with(
                "https://fallback.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().json(json!({
                        "model": "claude-opus-4-8",
                        "content": [
                            fallback,
                            { "type": "thinking", "thinking": "Check it.", "signature": "sig" },
                            { "type": "text", "text": "Checking." },
                            { "type": "tool_use", "id": "toolu_1", "name": "ping", "input": {} }
                        ],
                        "stop_reason": "tool_use"
                    })))
                    .push(client::response().json(json!({
                        "model": "claude-opus-4-8",
                        "content": [{ "type": "text", "text": "Done." }],
                        "stop_reason": "end_turn"
                    }))),
            )
            .prevent_stray_requests();

        let response = ai::prompt("Is it up?")
            .provider(
                Anthropic::with_api_key("sk-ant-test")
                    .base_url("https://fallback.anthropic.test/v1")
                    .header("anthropic-beta", "server-side-fallback-2026-07-01"),
            )
            .provider_options(ProviderOptions::new().set("anthropic", "fallbacks", json!("default")))
            .tool(ping_tool())
            .await
            .unwrap();
        assert_eq!(response.output, "Done.");

        let sent = http_fake.sent();
        assert_eq!(sent.len(), 2);
        for request in &sent {
            assert_eq!(
                request.header("anthropic-beta"),
                Some("server-side-fallback-2026-07-01")
            );
        }
        let body: Value = serde_json::from_slice(sent[1].body()).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                fallback,
                { "type": "thinking", "thinking": "Check it.", "signature": "sig" },
                { "type": "text", "text": "Checking." },
                { "type": "tool_use", "id": "toolu_1", "name": "ping", "input": {} }
            ])
        );
    })
    .await;
}

#[tokio::test]
async fn anthropic_streams_that_fall_back_partway_drop_the_declined_thinking_and_tool_calls() {
    let app = test_app();

    app.scope(async || {
        let fallback = json!({
            "type": "fallback",
            "from": { "model": "claude-fable-5" },
            "to": { "model": "claude-opus-4-8" },
            "trigger": { "type": "refusal", "category": null }
        });
        let events = [
            json!({ "type": "message_start", "message": { "model": "claude-fable-5" } }),
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking" } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "Old." } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "signature_delta", "signature": "old" } }),
            json!({ "type": "content_block_stop", "index": 0 }),
            json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "text" } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "text_delta", "text": "Let me " } }),
            json!({ "type": "content_block_stop", "index": 1 }),
            json!({ "type": "content_block_start", "index": 2, "content_block": { "type": "tool_use", "id": "toolu_old", "name": "ping" } }),
            json!({ "type": "content_block_stop", "index": 2 }),
            json!({ "type": "content_block_start", "index": 3, "content_block": fallback }),
            json!({ "type": "content_block_stop", "index": 3 }),
            json!({ "type": "content_block_start", "index": 4, "content_block": { "type": "thinking" } }),
            json!({ "type": "content_block_delta", "index": 4, "delta": { "type": "thinking_delta", "thinking": "New." } }),
            json!({ "type": "content_block_delta", "index": 4, "delta": { "type": "signature_delta", "signature": "new" } }),
            json!({ "type": "content_block_stop", "index": 4 }),
            json!({ "type": "content_block_start", "index": 5, "content_block": { "type": "text" } }),
            json!({ "type": "content_block_delta", "index": 5, "delta": { "type": "text_delta", "text": "check." } }),
            json!({ "type": "content_block_stop", "index": 5 }),
            json!({ "type": "content_block_start", "index": 6, "content_block": { "type": "tool_use", "id": "toolu_new", "name": "ping" } }),
            json!({ "type": "content_block_stop", "index": 6 }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" } }),
            json!({ "type": "message_stop" }),
        ];
        let sse = events.map(|event| format!("data: {event}\n\n")).concat();
        let done = concat!(
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let http_fake = client::fake()
            .with(
                "https://fallback-stream.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().body(sse))
                    .push(client::response().body(done)),
            )
            .prevent_stray_requests();

        let response = ai::prompt("Is it up?")
            .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://fallback-stream.anthropic.test/v1"))
            .tool(ping_tool())
            .stream()
            .finish()
            .await
            .unwrap();
        assert_eq!(response.steps[0].text, "Let me check.");
        assert_eq!(response.steps[0].model, "claude-opus-4-8");

        let body: Value = serde_json::from_slice(http_fake.sent()[1].body()).unwrap();
        assert_eq!(
            body["messages"].as_array().unwrap()[1..],
            [
                json!({ "role": "assistant", "content": [
                    { "type": "text", "text": "Let me " },
                    fallback,
                    { "type": "thinking", "thinking": "New.", "signature": "new" },
                    { "type": "text", "text": "check." },
                    { "type": "tool_use", "id": "toolu_new", "name": "ping", "input": {} }
                ] }),
                json!({ "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_new", "content": "pong" }
                ] }),
            ]
        );
    })
    .await;
}

fn ping_tool() -> Tool<ai::AnonymousAgent> {
    Tool::dynamic("ping", "Ping.", json!({ "type": "object" }), |_ctx, _args| async move {
        Ok(ToolOutput::Text("pong".into()))
    })
}

#[tokio::test]
async fn anthropic_sse_error_events_preserve_typed_errors_status_and_code() {
    use laravel::ai::{InsufficientCredits, Overloaded, ProviderError, RateLimited};

    let app = test_app();

    app.scope(async || {
        let sse_error = |err_type: &str, message: &str| {
            format!(
                "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{err_type}\",\"message\":\"{message}\"}}}}\n\n"
            )
        };

        let _http_fake = client::fake()
            .with(
                "https://sse-errors.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().body(sse_error("overloaded_error", "Overloaded")))
                    .push(client::response().body(sse_error("rate_limit_error", "Too many requests")))
                    .push(client::response().body(sse_error("billing_error", "Credit balance is too low")))
                    .push(client::response().body(sse_error("invalid_request_error", "Bad prompt")))
                    .push(client::response().body(sse_error("api_error", "Internal failure"))),
            )
            .prevent_stray_requests();

        let provider = || Anthropic::with_api_key("sk-ant-test").base_url("https://sse-errors.anthropic.test/v1");

        let overloaded = ai::prompt("Hi").provider(provider()).stream().finish().await.unwrap_err();
        assert!(overloaded.is::<Overloaded>(), "expected Overloaded, got: {overloaded:?}");

        let rate_limited = ai::prompt("Hi").provider(provider()).stream().finish().await.unwrap_err();
        assert!(
            rate_limited.is::<RateLimited>(),
            "expected RateLimited, got: {rate_limited:?}"
        );

        let billing = ai::prompt("Hi").provider(provider()).stream().finish().await.unwrap_err();
        assert!(
            billing.is::<InsufficientCredits>(),
            "expected InsufficientCredits, got: {billing:?}"
        );

        let invalid = ai::prompt("Hi").provider(provider()).stream().finish().await.unwrap_err();
        let invalid_err = invalid
            .downcast_ref::<ProviderError>()
            .expect("invalid_request_error should downcast to ProviderError");
        assert_eq!(invalid_err.status, Some(400));
        assert_eq!(invalid_err.code.as_deref(), Some("invalid_request_error"));
        assert!(!invalid_err.failoverable);

        let api_err = ai::prompt("Hi").provider(provider()).stream().finish().await.unwrap_err();
        let api_err = api_err
            .downcast_ref::<ProviderError>()
            .expect("api_error should downcast to ProviderError");
        assert_eq!(api_err.status, Some(500));
        assert_eq!(api_err.code.as_deref(), Some("api_error"));
        assert!(api_err.failoverable);
    })
    .await;
}

#[tokio::test]
async fn streams_that_fail_partway_run_on_error_instead_of_on_finish_or_on_abort() {
    static OUTCOMES: Mutex<Vec<&str>> = Mutex::new(Vec::new());

    fn failing_prompt() -> ai::Stream {
        ai::prompt("Hi")
            .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://on-error.anthropic.test/v1"))
            .stream()
            .on_finish(async |_| {
                OUTCOMES.lock().unwrap().push("finished");
                Ok(())
            })
            .on_abort(|| OUTCOMES.lock().unwrap().push("aborted"))
            .on_error(async |error| {
                assert!(error.is::<ai::Overloaded>(), "unexpected error: {error:?}");
                OUTCOMES.lock().unwrap().push("failed");
                Err(Error::msg("the failure couldn't be recorded"))
            })
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/sse", async || failing_prompt());
                route.get("/vercel", async || failing_prompt().vercel());
                route.get("/agui", async || failing_prompt().ag_ui());
            });
        })
        .create();
    let partial_reply = concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Partial\"}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
    );

    app.scope(async || {
        let _http = client::fake()
            .with(
                "https://on-error.anthropic.test/*",
                client::response().body(partial_reply),
            )
            .prevent_stray_requests();

        for path in ["/sse", "/vercel", "/agui"] {
            let body = app.get(path).await.text();
            assert!(body.contains("Partial"), "{path}: {body}");
            assert!(body.contains("An error occurred."), "{path}: {body}");
            assert_eq!(std::mem::take(&mut *OUTCOMES.lock().unwrap()), ["failed"], "{path}");
        }

        let error = failing_prompt().finish().await.unwrap_err();
        assert!(error.is::<ai::Overloaded>(), "unexpected error: {error:?}");
        assert_eq!(*OUTCOMES.lock().unwrap(), ["failed"]);
    })
    .await;
}

#[tokio::test]
async fn typesafe_errors_expose_the_detail_message_and_error_type() {
    test_app()
        .scope(async || {
            for (status, detail, message, code) in [
                (
                    400,
                    json!({"error_type": "api_usage_error", "message": "Unknown model: jev-1.14"}),
                    "Unknown model: jev-1.14",
                    Some("api_usage_error"),
                ),
                (404, json!("Not Found"), "Not Found", None),
            ] {
                let _http = client::fake()
                    .with(
                        "https://api.typesafe.ai/v1/systemone",
                        client::response().status(status).json(json!({"detail": detail})),
                    )
                    .prevent_stray_requests();

                let error = ai::classify("I was charged twice.")
                    .decide("Is this about billing?")
                    .provider(laravel::config::ai::TypeSafe::with_api_key("ts-test-key"))
                    .await
                    .unwrap_err();
                let error = error.downcast_ref::<ai::ProviderError>().unwrap();
                assert_eq!(error.message, message);
                assert_eq!(error.code.as_deref(), code);
                assert_eq!(error.status, Some(status));
            }
        })
        .await;
}

#[tokio::test]
async fn openai_compatible_classifies_errors_in_successful_responses() {
    test_app()
        .scope(async || {
            let invalid = json!({"error": {"code": 400, "message": "Invalid key: sk-test"}});
            let rate_limit = json!({"error": {"code": 429, "message": "Slow down"}});
            let choice = json!({"choices": [{
                "delta": {"content": "Partial"},
                "error": {"code": 502, "message": "Upstream failed"}
            }]});
            let _http = client::fake()
                .with(
                    "https://compatible.test/*",
                    client::sequence()
                        .push(client::response().json(invalid))
                        .push(client::response().body(format!("data: {rate_limit}\n\ndata: [DONE]\n\n")))
                        .push(client::response().body(format!("data: {choice}\n\ndata: [DONE]\n\n"))),
                )
                .prevent_stray_requests();
            let prompt =
                || ai::prompt("Hi").provider(OpenAiCompatible::new("https://compatible.test/v1").api_key("sk-test"));

            let error = prompt().await.unwrap_err();
            let error = error.downcast_ref::<ai::ProviderError>().unwrap();
            assert_eq!(error.status, Some(400));
            assert!(!error.failoverable);
            assert_eq!(error.message, "Invalid key: [redacted]");

            let error = prompt().stream().finish().await.unwrap_err();
            assert!(error.is::<ai::RateLimited>());

            let error = prompt().stream().finish().await.unwrap_err();
            let error = error.downcast_ref::<ai::ProviderError>().unwrap();
            assert_eq!(error.status, Some(502));
            assert_eq!(error.message, "Upstream failed");
        })
        .await;
}

#[tokio::test]
async fn provider_errors_redact_an_api_key_that_the_provider_quotes() {
    const KEY: &str = "gsk-6d7e8f9a0b1c";
    let quoted = json!({ "type": "error", "error": { "message": format!("Invalid API Key: {KEY}") } });
    let streamed = client::response().body(format!("data: {quoted}\n\n"));

    test_app()
        .scope(async || {
            let _http = client::fake()
                .with(
                    "https://compat.quotes.test/*",
                    client::response().status(401).json(&quoted),
                )
                .with("https://gemini.quotes.test/*", client::response().json(&quoted))
                .with(
                    "https://cloud.quotes.test/*",
                    client::response().status(429).json(&quoted),
                )
                .with("https://gemini-stream.quotes.test/*", streamed.clone())
                .with("https://openai-stream.quotes.test/*", streamed.clone())
                .with("https://anthropic-stream.quotes.test/*", streamed)
                .prevent_stray_requests();
            let compat = OpenAiCompatible::new("https://compat.quotes.test/v1").api_key(KEY);
            let gemini = Gemini::with_api_key(KEY).base_url("https://gemini.quotes.test/v1beta");
            let cloud = LaravelCloud::with_api_key(KEY).url("https://cloud.quotes.test");
            let gemini_stream = Gemini::with_api_key(KEY).base_url("https://gemini-stream.quotes.test/v1beta");
            let openai_stream = OpenAi::with_api_key(KEY).base_url("https://openai-stream.quotes.test/v1");
            let anthropic_stream = Anthropic::with_api_key(KEY).base_url("https://anthropic-stream.quotes.test/v1");

            let mut errors = Vec::new();
            for provider in [ProviderTarget::from(compat), gemini.into(), cloud.into()] {
                errors.push(ai::prompt("Hi").provider(provider).await.unwrap_err());
            }
            for provider in [
                ProviderTarget::from(gemini_stream),
                openai_stream.into(),
                anthropic_stream.into(),
            ] {
                errors.push(ai::prompt("Hi").provider(provider).stream().finish().await.unwrap_err());
            }

            for error in errors {
                assert!(error.to_string().ends_with("Invalid API Key: [redacted]"), "{error}");
                assert!(!format!("{error:?}").contains(KEY), "{error:?}");
            }
        })
        .await;
}

#[tokio::test]
async fn token_usage_reporting_matches_provider_and_protocol_contracts() {
    use laravel::ai::events::StepFailed;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/agui-usage", async || {
                    ai::prompt("Tell me")
                        .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://usage.anthropic.test/v1"))
                        .stream()
                        .ag_ui()
                });
            });
        })
        .create();

    app.scope(async || {
        // 1. Anthropic non-streaming: exclusive cache buckets + thinking_tokens...
        let anthropic_json = json!({
            "id": "msg_u1",
            "model": "claude-sonnet-5-5",
            "content": [{ "type": "text", "text": "Hello" }],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 25,
                "output_tokens": 15,
                "cache_creation_input_tokens": 5,
                "cache_read_input_tokens": 3,
                "output_tokens_details": { "thinking_tokens": 9 }
            }
        });

        // 2a. Anthropic SSE: message_delta repeats input_tokens without repeating cache fields + adds thinking_tokens...
        let anthropic_sse_partial_delta = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_u2\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":42,\"output_tokens\":0,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":50}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":42,\"output_tokens\":10,\"output_tokens_details\":{\"thinking_tokens\":6}}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        // 2b. Anthropic SSE: message_delta overrides all cumulative counts...
        let anthropic_sse_cumulative_delta = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_u3\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":2679,\"output_tokens\":3,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":10682,\"output_tokens\":510,\"cache_creation_input_tokens\":25,\"cache_read_input_tokens\":75}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        // 2c. Anthropic SSE errors: one after message_start (keeps usage), one before (none)...
        let anthropic_sse_err_with_usage = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_u4\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_read_input_tokens\":5}}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Server overloaded\"}}\n\n",
        );
        let anthropic_sse_err_no_usage = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Server overloaded\"}}\n\n",
        );
        let anthropic_sse_agui_length = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_u5\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Truncated\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":5,\"output_tokens_details\":{\"thinking_tokens\":2}}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        // 3. OpenAI Responses: cache_write_tokens + response.failed with/without usage...
        let openai_sse_cache_write = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_u1\",\"model\":\"gpt-6.2-sol\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"Hello\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_u1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":8817,\"output_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":0,\"cache_write_tokens\":8814},\"output_tokens_details\":{\"reasoning_tokens\":12}}}}\n\n",
        );
        let openai_sse_failed_with_usage = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_u2\",\"model\":\"gpt-6.2-sol\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_u2\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"Boom\"},\"usage\":{\"input_tokens\":42,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens_details\":{\"reasoning_tokens\":0}}}}\n\n",
        );
        let openai_sse_failed_null_usage = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_u3\",\"model\":\"gpt-6.2-sol\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_u3\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"Boom\"},\"usage\":null}}\n\n",
        );

        // 4. OpenAI-compatible: prompt_tokens_details.cache_write_tokens...
        let compat_json = json!({
            "id": "chatcmpl-u1",
            "model": "custom-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Hi" },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "prompt_tokens_details": { "cached_tokens": 10, "cache_write_tokens": 40 },
                "completion_tokens_details": { "reasoning_tokens": 8 }
            }
        });

        let _http_fake = client::fake()
            .with(
                "https://usage.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().json(&anthropic_json))
                    .push(client::response().body(anthropic_sse_partial_delta))
                    .push(client::response().body(anthropic_sse_cumulative_delta))
                    .push(client::response().body(anthropic_sse_err_with_usage))
                    .push(client::response().body(anthropic_sse_err_no_usage))
                    .push(client::response().body(anthropic_sse_agui_length)),
            )
            .with(
                "https://usage.openai.test/v1/responses",
                client::sequence()
                    .push(client::response().body(openai_sse_cache_write))
                    .push(client::response().body(openai_sse_failed_with_usage))
                    .push(client::response().body(openai_sse_failed_null_usage)),
            )
            .with(
                "https://usage.compat.test/v1/chat/completions",
                client::response().json(&compat_json),
            )
            .prevent_stray_requests();

        let ant = || Anthropic::with_api_key("sk-ant-test").base_url("https://usage.anthropic.test/v1");
        let oai = || OpenAi::with_api_key("sk-oai-test").base_url("https://usage.openai.test/v1");
        let compat = OpenAiCompatible::new("https://usage.compat.test/v1").default_model("custom-model");

        let r1 = ai::prompt("Hi").provider(ant()).await.unwrap();
        assert_eq!(r1.usage.input_tokens, 33);
        assert_eq!(r1.usage.uncached_input_tokens(), 25);
        assert_eq!(r1.usage.output_tokens, 15);
        assert_eq!(r1.usage.cache_write_input_tokens, Some(5));
        assert_eq!(r1.usage.cache_read_input_tokens, Some(3));
        assert_eq!(r1.usage.reasoning_tokens, Some(9));

        let r2 = ai::prompt("Hi").provider(ant()).stream().finish().await.unwrap();
        assert_eq!(r2.usage.input_tokens, 192);
        assert_eq!(r2.usage.uncached_input_tokens(), 42);
        assert_eq!(r2.usage.output_tokens, 10);
        assert_eq!(r2.usage.cache_write_input_tokens, Some(100));
        assert_eq!(r2.usage.cache_read_input_tokens, Some(50));
        assert_eq!(r2.usage.reasoning_tokens, Some(6));

        let r3 = ai::prompt("Hi").provider(ant()).stream().finish().await.unwrap();
        assert_eq!(r3.usage.input_tokens, 10782);
        assert_eq!(r3.usage.output_tokens, 510);
        assert_eq!(r3.usage.cache_write_input_tokens, Some(25));
        assert_eq!(r3.usage.cache_read_input_tokens, Some(75));

        let events = laravel::event::fake();
        let _ = ai::prompt("Hi").provider(ant()).stream().finish().await.unwrap_err();
        let _ = ai::prompt("Hi").provider(ant()).stream().finish().await.unwrap_err();

        let o1 = ai::prompt("Hi").provider(oai()).stream().finish().await.unwrap();
        assert_eq!(o1.usage.input_tokens, 8817);
        assert_eq!(o1.usage.uncached_input_tokens(), 3);
        assert_eq!(o1.usage.output_tokens, 120);
        assert_eq!(o1.usage.cache_read_input_tokens, Some(0));
        assert_eq!(o1.usage.cache_write_input_tokens, Some(8814));
        assert_eq!(o1.usage.reasoning_tokens, Some(12));

        let _ = ai::prompt("Hi").provider(oai()).stream().finish().await.unwrap_err();
        let _ = ai::prompt("Hi").provider(oai()).stream().finish().await.unwrap_err();

        let failed = events.dispatched::<StepFailed>();
        assert_eq!(failed.len(), 4);
        assert_eq!(
            failed[0].usage,
            Some(Usage {
                input_tokens: 15,
                output_tokens: 0,
                cache_read_input_tokens: Some(5),
                cache_write_input_tokens: None,
                reasoning_tokens: None,
            })
        );
        assert_eq!(failed[1].usage, None);
        assert_eq!(
            failed[2].usage,
            Some(Usage {
                input_tokens: 42,
                output_tokens: 7,
                cache_read_input_tokens: Some(0),
                cache_write_input_tokens: None,
                reasoning_tokens: Some(0),
            })
        );
        assert_eq!(failed[3].usage, None);

        let c1 = ai::prompt("Hi").provider(compat).await.unwrap();
        assert_eq!(c1.usage.input_tokens, 100);
        assert_eq!(c1.usage.uncached_input_tokens(), 50);
        assert_eq!(c1.usage.output_tokens, 50);
        assert_eq!(c1.usage.cache_read_input_tokens, Some(10));
        assert_eq!(c1.usage.cache_write_input_tokens, Some(40));
        assert_eq!(c1.usage.reasoning_tokens, Some(8));

        // 5. AG-UI RUN_FINISHED carries combined usage and finishReason metadata...
        let agui_res = app.get("/agui-usage").await;
        agui_res.assert_ok();
        let agui_body = agui_res.text();
        let finished_frame = agui_body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
            .find(|v| v.get("type").and_then(Value::as_str) == Some("RUN_FINISHED"))
            .expect("RUN_FINISHED frame");
        assert_eq!(finished_frame["usage"][0]["provider"], json!("anthropic"));
        assert_eq!(finished_frame["usage"][0]["model"], json!("claude-sonnet-5-5"));
        assert_eq!(finished_frame["usage"][0]["inputTokens"], json!(10));
        assert_eq!(finished_frame["usage"][0]["outputTokens"], json!(5));
        assert_eq!(finished_frame["usage"][0]["totalTokens"], json!(15));
        assert_eq!(finished_frame["usage"][0]["reasoningTokens"], json!(2));
        assert!(finished_frame["usage"][0].get("cachedInputTokens").is_none());
        assert_eq!(finished_frame["metadata"]["finishReason"], json!("length"));
    })
    .await;
}

#[tokio::test]
async fn openai_chooses_strict_mode_per_schema() {
    #[derive(Debug, Serialize, Deserialize, Schema)]
    struct Product {
        options: Option<std::collections::HashMap<String, String>>,
    }

    test_app()
        .scope(async || {
            let url = "https://schema.test/v1";
            let text = r#"{"options":{"size":"M"}}"#;
            let http = client::fake()
                .with(
                    "https://schema.test/v1/responses",
                    client::response().json(json!({
                        "status": "completed",
                        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
                    })),
                )
                .with(
                    "https://schema.test/v1/chat/completions",
                    client::response().json(json!({
                        "choices": [{ "message": { "content": text }, "finish_reason": "stop" }],
                    })),
                )
                .prevent_stray_requests();

            let providers: [ProviderTarget; 2] = [
                OpenAi::with_api_key("key").base_url(url).into(),
                OpenAiCompatible::new(url).default_model("llama-3.3").into(),
            ];
            for provider in providers {
                let filter = json!({ "type": "object", "properties": { "value": {} } });
                let checkout = json!({ "type": "object", "properties": {} });
                ai::prompt("Find a shirt in size M.")
                    .provider(provider)
                    .output::<Product>()
                    .tool(Tool::client("filter", "Filter products.", filter).strict(true))
                    .tool(Tool::client("checkout", "Check out.", checkout).strict(true))
                    .await
                    .unwrap();
            }

            http.assert_sent_count(2);
            for (request, _) in http.recorded() {
                let body: Value = serde_json::from_slice(request.body()).unwrap();
                let (format, filter, checkout) = if let Some(text) = body.get("text") {
                    (&text["format"], &body["tools"][0], &body["tools"][1])
                } else {
                    (
                        &body["response_format"]["json_schema"],
                        &body["tools"][0]["function"],
                        &body["tools"][1]["function"],
                    )
                };
                assert_eq!(format["strict"], false);
                assert_eq!(format["schema"], Product::schema());
                assert_eq!(filter["strict"], false);
                assert_eq!(checkout["strict"], true);
                assert_eq!(checkout["parameters"]["additionalProperties"], false);
            }
        })
        .await;
}

#[tokio::test]
async fn openai_responses_wire_adapter_and_provider_failover() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai {
                default: "resilient".into(),
                ..Default::default()
            };
            let openai = OpenAi {
                api_key: Some("sk-openai-test".into()),
                base_url: "https://api.openai.test/v1".into(),
                ..Default::default()
            };
            ai_cfg.add_provider("openai", openai);
            ai_cfg.add_provider(
                "local",
                OpenAiCompatible::new("https://local.llm.test/v1").default_model("llama-3.3"),
            );
            ai_cfg.add_provider("resilient", ProviderConfig::failover(["openai", "local"]));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let local_json = json!({
            "id": "chatcmpl-1",
            "model": "llama-3.3",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Fallback worked!" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 3 }
        });

        let local_sse = concat!(
            "data: {\"id\":\"chatcmpl-2\",\"model\":\"llama-3.3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Streamed fallback!\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-2\",\"model\":\"llama-3.3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":6,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n",
        );

        // OpenAI returns 429 rate-limit -> automatically fails over to OpenAI-compatible `local`!
        let _http_fake = client::fake()
            .with(
                "https://api.openai.test/v1/responses",
                client::response()
                    .status(429)
                    .body(r#"{"error":{"message":"rate limit"}}"#),
            )
            .with(
                "https://local.llm.test/v1/chat/completions",
                client::sequence()
                    .push(client::response().json(&local_json))
                    .push(client::response().body(local_sse)),
            )
            .prevent_stray_requests();

        let response = ai::prompt("Test failover").await.unwrap();
        assert_eq!(response.output, "Fallback worked!");
        assert_eq!(response.provider, "local");
        assert_eq!(response.usage.input_tokens, 5);
        assert_eq!(response.usage.output_tokens, 3);

        let streamed = ai::prompt("Test streaming failover")
            .stream()
            .finish()
            .await
            .unwrap();
        assert_eq!(streamed.output, "Streamed fallback!");
        assert_eq!(streamed.provider, "local");
        assert_eq!(streamed.usage.input_tokens, 6);
        assert_eq!(streamed.usage.output_tokens, 4);
    })
    .await;
}

#[tokio::test]
async fn openai_refusals_keep_their_text_and_skip_structured_output_repair() {
    let reply = json!({
        "status": "completed",
        "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "I can't help."}]}],
    });
    let events = [
        json!({"type": "response.refusal.delta", "delta": "I can't"}),
        json!({"type": "response.refusal.delta", "delta": " help."}),
        json!({"type": "response.refusal.done", "refusal": "I can't help."}),
        json!({"type": "response.completed", "response": reply}),
    ];

    test_app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://api.openai.test/v1/responses",
                    client::sequence()
                        .push(reply.clone())
                        .push(events.map(|event| format!("data: {event}\n\n")).concat())
                        .when_empty(reply),
                )
                .prevent_stray_requests();
            let provider = OpenAi::with_api_key("key").base_url("https://api.openai.test/v1");
            let prompt = || ai::prompt("Classify this ticket").provider(provider.clone());

            for response in [prompt().await.unwrap(), prompt().stream().finish().await.unwrap()] {
                assert_eq!(response.text, "I can't help.");
                assert_eq!(response.finish_reason, ai::FinishReason::ContentFilter);
            }

            let error = prompt().output::<TicketTriage>().await.unwrap_err();
            let invalid = error.downcast_ref::<ai::InvalidOutput>().unwrap();
            assert!(invalid.reason.contains("refused"));
            assert!(invalid.reason.contains("I can't help."));
            http.assert_sent_count(3);
        })
        .await;
}

#[tokio::test]
async fn failover_triggers_on_http_client_connection_errors() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai {
                default: "resilient".into(),
                ..Default::default()
            };
            let openai = OpenAi {
                api_key: Some("sk-openai-test".into()),
                base_url: "https://api.openai.test/v1".into(),
                ..Default::default()
            };
            ai_cfg.add_provider("openai", openai);
            ai_cfg.add_provider(
                "local",
                OpenAiCompatible::new("https://local.llm.test/v1").default_model("llama-3.3"),
            );
            ai_cfg.add_provider("resilient", ProviderConfig::failover(["openai", "local"]));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let local_json = json!({
            "id": "chatcmpl-1",
            "model": "llama-3.3",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Recovered from connection error!" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 4 }
        });

        let _http_fake = client::fake()
            .with("https://api.openai.test/v1/responses", client::failed_connection())
            .with(
                "https://local.llm.test/v1/chat/completions",
                client::response().json(&local_json),
            )
            .prevent_stray_requests();

        let response = ai::prompt("Test connection failover").await.unwrap();
        assert_eq!(response.output, "Recovered from connection error!");
        assert_eq!(response.provider, "local");
    })
    .await;
}

#[tokio::test]
async fn failover_after_a_tool_step_continues_the_run_on_the_next_provider() {
    use laravel::config::database::ConnectionConfig;

    static REFUNDS: AtomicUsize = AtomicUsize::new(0);

    /// Refund the order.
    #[ai::tool]
    async fn issue_refund() -> Result<String> {
        REFUNDS.fetch_add(1, Ordering::SeqCst);
        Ok("refunded".into())
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai {
                default: "resilient".into(),
                ..Default::default()
            };
            ai_cfg.add_provider(
                "primary",
                OpenAiCompatible::new("https://primary.llm.test/v1").default_model("m1"),
            );
            ai_cfg.add_provider(
                "backup",
                OpenAiCompatible::new("https://backup.llm.test/v1").default_model("m2"),
            );
            ai_cfg.add_provider("resilient", ProviderConfig::failover(["primary", "backup"]));
            config.set(ai_cfg);
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }
        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        let tool_call_json = json!({
            "id": "chatcmpl-1",
            "model": "m1",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_a",
                        "type": "function",
                        "function": { "name": "issue_refund", "arguments": "{}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let tool_call_sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"issue_refund\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"m1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let text_json = json!({
            "id": "chatcmpl-2",
            "model": "m2",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Refunded." },
                "finish_reason": "stop"
            }]
        });
        let text_sse = concat!(
            "data: {\"id\":\"chatcmpl-2\",\"model\":\"m2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Refunded.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        let http = client::fake()
            .with(
                "https://primary.llm.test/v1/chat/completions",
                client::sequence()
                    .push(client::response().json(&tool_call_json))
                    .push(client::response().status(503))
                    .push(client::response().body(tool_call_sse))
                    .push(client::response().status(503)),
            )
            .with(
                "https://backup.llm.test/v1/chat/completions",
                client::sequence()
                    .push(client::response().json(&text_json))
                    .push(client::response().body(text_sse)),
            )
            .prevent_stray_requests();

        for streaming in [false, true] {
            REFUNDS.store(0, Ordering::SeqCst);
            let prompt = ai::agent("Handle refunds.")
                .for_user(("user", 1))
                .prompt("Refund order 42")
                .tool(issue_refund::tool());
            let response = if streaming {
                prompt.stream().finish().await.unwrap()
            } else {
                prompt.await.unwrap()
            };

            assert_eq!(response.output, "Refunded.");
            assert_eq!(response.provider, "backup");
            assert_eq!(REFUNDS.load(Ordering::SeqCst), 1);

            let recorded = http.recorded();
            let backup_body: Value = serde_json::from_slice(recorded.last().unwrap().0.body()).unwrap();
            let sent_roles: Vec<&str> = backup_body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message["role"].as_str().unwrap())
                .collect();
            assert_eq!(sent_roles, ["system", "user", "assistant", "tool"]);

            #[derive(laravel::db::FromRow)]
            struct StoredMessage {
                role: String,
            }
            let stored_roles: Vec<String> = laravel::db::table("agent_conversation_messages")
                .select(["role"])
                .filter(laravel::db::col("conversation_id").eq(response.conversation_id.as_deref().unwrap()))
                .order_by(laravel::db::col("id").asc())
                .get::<StoredMessage>()
                .await
                .unwrap()
                .into_iter()
                .map(|message| message.role)
                .collect();
            assert_eq!(stored_roles, ["user", "assistant", "tool", "assistant"]);
        }
    })
    .await;
}

#[tokio::test]
async fn steps_keep_the_usage_object_their_provider_reported() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .create();

    app.scope(async || {
        let usage = json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "speed": "fast",
            "server_tool_use": { "web_search_requests": 3 }
        });
        let message = json!({
            "id": "msg_1",
            "model": "claude-opus-5-5",
            "content": [{ "type": "text", "text": "Hello" }],
            "stop_reason": "end_turn",
            "usage": usage
        });
        // The stream reports the speed when the message starts and counts the searches when it ends...
        let stream = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1,\"speed\":\"fast\",\"server_tool_use\":{\"web_search_requests\":0}}}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5,\"server_tool_use\":{\"web_search_requests\":3}}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let _http = client::fake()
            .with(
                "https://api.anthropic.com/v1/messages",
                client::sequence()
                    .push(client::response().json(&message))
                    .push(client::response().body(stream)),
            )
            .prevent_stray_requests();

        let anthropic = || Anthropic::with_api_key("sk-ant-test");
        let prompted = ai::prompt("Hi").provider(anthropic()).await.unwrap();
        let streamed = ai::prompt("Hi").provider(anthropic()).stream().finish().await.unwrap();

        assert_eq!(prompted.steps[0].raw_usage, usage);
        assert_eq!(streamed.steps[0].raw_usage, usage);
    })
    .await;
}

#[tokio::test]
async fn laravel_cloud_gateway_routes_anthropic_and_open_responses_and_enforces_rules() {
    use laravel::ai::{Attachment, ProviderOptions};

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            // Intentionally include `/v1/anthropic/v1` suffix to verify root URL normalization...
            ai_cfg.add_provider(
                "laravel-cloud",
                LaravelCloud::default()
                    .api_key("lc-gw-secret")
                    .url("https://gateway.laravel.test/v1/anthropic/v1")
                    .header("X-Custom-Tenant", "acme"),
            );
            ai_cfg.add_provider(
                "backup",
                OpenAiCompatible::new("https://backup.llm.test/v1").default_model("llama-3.3"),
            );
            ai_cfg.add_provider("cloud-failover", ProviderConfig::failover(["laravel-cloud", "backup"]));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // 1. Claude model routes to `/v1/anthropic/v1/messages` with Bearer auth, strips `anthropic/`
        //    on the wire, restores catalog model ID on response, and filters Open Responses replay blocks...
        let anthropic_json = json!({
            "id": "msg_lc_1",
            "model": "arn:aws:bedrock:us-east-1::inference-profile/us.anthropic.claude-sonnet-5",
            "content": [{ "type": "text", "text": "Hello via Cloud Anthropic!" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 11, "output_tokens": 6 }
        });

        let openai_tool_step = json!({
            "id": "resp_lc_1",
            "model": "openai/gpt-5",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_lc_1",
                "name": "ping",
                "arguments": "{}"
            }],
            "usage": { "input_tokens": 10, "output_tokens": 4 }
        });
        let openai_final_step = json!({
            "id": "resp_lc_2",
            "model": "openai/gpt-5",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Hello via Cloud Open Responses!" }]
            }],
            "usage": { "input_tokens": 14, "output_tokens": 6 }
        });

        let http_fake = client::fake()
            .with(
                "https://gateway.laravel.test/v1/anthropic/v1/messages",
                client::response().json(&anthropic_json),
            )
            .with(
                "https://gateway.laravel.test/v1/openai/v1/responses",
                client::sequence()
                    .push(client::response().json(&openai_tool_step))
                    .push(client::response().json(&openai_final_step)),
            )
            .prevent_stray_requests();

        let mut prior_openai_msg = Message::assistant("Previous OpenAI turn");
        prior_openai_msg.replay_provider = Some("laravel-cloud".into());
        prior_openai_msg
            .replay_blocks
            .push(ReplayBlock::new(json!({ "type": "reasoning", "summary": [] })));

        let claude_resp = ai::agent("Be concise.")
            .provider("laravel-cloud")
            .model("anthropic/claude-sonnet-5")
            .messages(vec![prior_openai_msg])
            .provider_options(
                ProviderOptions::new()
                    .set("anthropic", "metadata", json!({ "user_id": "u1" }))
                    .set("laravel-cloud", "metadata", json!({ "user_id": "override" })),
            )
            .prompt("Hi Claude")
            .await
            .unwrap();
        assert_eq!(claude_resp.output, "Hello via Cloud Anthropic!");
        // Catalog model ID preserved even though upstream answered with a Bedrock ARN...
        assert_eq!(claude_resp.model, "anthropic/claude-sonnet-5");

        // 2. Non-Claude model routes to `/v1/openai/v1/responses`, stateless across tool steps
        //    (no `previous_response_id`), and filters Anthropic `thinking` replay blocks...
        let mut prior_anthropic_msg = Message::assistant("Previous Claude turn");
        prior_anthropic_msg.replay_provider = Some("laravel-cloud".into());
        prior_anthropic_msg.replay_blocks.push(ReplayBlock::new(json!({
            "type": "thinking",
            "thinking": "internal thought",
            "signature": "sig_1"
        })));

        let ping = Tool::dynamic("ping", "Ping.", json!({ "type": "object" }), |_ctx, _args| async move {
            Ok(ToolOutput::Text("pong".into()))
        });

        let gpt_resp = ai::agent("Be concise.")
            .provider("laravel-cloud")
            .model("openai/gpt-5")
            .messages(vec![prior_anthropic_msg])
            .tool(ping)
            .prompt("Hi GPT")
            .await
            .unwrap();
        assert_eq!(gpt_resp.output, "Hello via Cloud Open Responses!");
        assert_eq!(gpt_resp.steps.len(), 2);

        let sent = http_fake.sent();
        assert_eq!(sent.len(), 3);

        // Verify Anthropic wire request: Bearer auth (not x-api-key), stripped model, merged options,
        // and Open Responses `reasoning` replay block filtered out...
        assert_eq!(sent[0].header("authorization"), Some("Bearer lc-gw-secret"));
        assert_eq!(sent[0].header("x-api-key"), None);
        assert_eq!(sent[0].header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(sent[0].header("x-custom-tenant"), Some("acme"));
        let ant_body: Value = serde_json::from_slice(sent[0].body()).unwrap();
        assert_eq!(ant_body["model"], "claude-sonnet-5");
        assert_eq!(ant_body["metadata"]["user_id"], "override");
        assert!(
            !ant_body["messages"].to_string().contains("\"reasoning\""),
            "expected Open Responses replay blocks to be filtered out for Anthropic"
        );

        // Verify Open Responses wire requests: Bearer auth, stateless (no `previous_response_id`),
        // and Anthropic `thinking` replay block filtered out...
        assert_eq!(sent[1].header("authorization"), Some("Bearer lc-gw-secret"));
        assert_eq!(sent[1].header("x-custom-tenant"), Some("acme"));
        let oai_step1: Value = serde_json::from_slice(sent[1].body()).unwrap();
        assert_eq!(oai_step1["model"], "openai/gpt-5");
        assert!(
            !oai_step1["input"].to_string().contains("\"thinking\""),
            "expected Anthropic thinking replay blocks to be filtered out for Open Responses"
        );
        let oai_step2: Value = serde_json::from_slice(sent[2].body()).unwrap();
        assert!(
            oai_step2.get("previous_response_id").is_none(),
            "Laravel Cloud Open Responses must stay stateless"
        );
        assert!(
            oai_step2["input"].as_array().unwrap().len() >= 3,
            "stateless step 2 must send full history: {}",
            oai_step2["input"]
        );

        // 3. Remote file URL attachments are rejected before hitting the network...
        let url_err = ai::agent("Inspect image.")
            .provider("laravel-cloud")
            .attach(Attachment::from_url("https://example.com/photo.png", "image/png"))
            .prompt("Describe it")
            .await
            .unwrap_err();
        assert!(url_err.to_string().contains("remote file URLs"));

        drop(http_fake);

        // 4. 429 `rate_limited` without `Retry-After` is treated as invalid key (no failover),
        //    whereas 520 overloaded fails over to `backup`...
        let backup_json = json!({
            "id": "chatcmpl-backup",
            "model": "llama-3.3",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Backup answered!" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 4, "completion_tokens": 3 }
        });

        let _lockout_fake = client::fake()
            .with(
                "https://gateway.laravel.test/v1/anthropic/v1/messages",
                client::sequence()
                    .push(
                        client::response()
                            .status(429)
                            .body(r#"{"error":{"code":"rate_limited","message":"invalid key lockout"}}"#),
                    )
                    .push(
                        client::response()
                            .status(520)
                            .body(r#"{"error":{"message":"origin error"}}"#),
                    ),
            )
            .with(
                "https://backup.llm.test/v1/chat/completions",
                client::response().json(&backup_json),
            )
            .prevent_stray_requests();

        let lockout_err = ai::agent("Hi")
            .provider("cloud-failover")
            .prompt("Test lockout")
            .await
            .unwrap_err();
        assert!(lockout_err.to_string().contains("invalid key lockout"));

        let failover_ok = ai::agent("Hi")
            .provider("cloud-failover")
            .prompt("Test 520 failover")
            .await
            .unwrap();
        assert_eq!(failover_ok.output, "Backup answered!");
    })
    .await;
}

#[tokio::test]
async fn xai_text_options_override_openai_defaults() {
    test_app()
        .scope(async || {
            let http = client::fake().with("*", json!({ "status": "completed", "output": [] }));
            let options = ProviderOptions::new()
                .set("openai", "user", json!("user-42"))
                .set("openai", "store", json!(true))
                .set("xai", "store", json!(false));

            ai::prompt("Hi")
                .provider(laravel::config::ai::Xai::with_api_key("key"))
                .provider_options(options)
                .await
                .unwrap();

            let body = http.sent()[0].data();
            assert_eq!(body["user"], "user-42");
            assert_eq!(body["store"], false);
        })
        .await;
}

#[tokio::test]
async fn web_search_domain_filters() {
    test_app()
        .scope(async || {
            let allowed = ai::tools::web_search().allow_domains(["rust-lang.org", "docs.rs"]);
            let blocked = ai::ProviderTool::WebSearch {
                max_uses: None,
                allowed_domains: vec![],
                blocked_domains: vec!["example.com".into()],
            };
            let openai = ProviderTarget::from(OpenAi::with_api_key("key"));
            let xai = ProviderTarget::from(laravel::config::ai::Xai::with_api_key("key"));

            for (provider, blocked_key) in [(openai, "blocked_domains"), (xai, "excluded_domains")] {
                for (search, filters) in [
                    (
                        allowed.clone(),
                        json!({ "allowed_domains": ["rust-lang.org", "docs.rs"] }),
                    ),
                    (blocked.clone(), json!({ (blocked_key): ["example.com"] })),
                ] {
                    let http = client::fake().with("*", json!({ "status": "completed", "output": [] }));
                    ai::prompt("What changed in Rust?")
                        .provider(provider.clone())
                        .tool(search)
                        .await
                        .unwrap();
                    assert_eq!(
                        http.sent()[0].data()["tools"],
                        json!([{ "type": "web_search", "filters": filters }])
                    );
                }
            }

            let http = client::fake();
            for search in [allowed, blocked] {
                let error = ai::prompt("What changed in Rust?")
                    .provider(Gemini::with_api_key("key"))
                    .tool(search)
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("domain"), "{error}");
            }
            http.assert_nothing_sent();
        })
        .await;
}

#[tokio::test]
async fn gemini_interactions_wire_adapter_handles_json_sse_tools_citations_and_errors() {
    #[derive(Debug, Schema, Serialize, Deserialize, PartialEq)]
    struct WeatherReport {
        city: String,
        note: Option<String>,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai = Ai::default();
            ai.add_provider(
                "gemini",
                Gemini::with_api_key("gem-test-key")
                    .base_url("https://gemini.local.test/v1beta")
                    .header("x-tenant", "omega"),
            );
            ai.add_provider(
                "backup",
                OpenAiCompatible::new("https://backup.local.test/v1")
                    .api_key("bk")
                    .default_model("llama-3.3"),
            );
            ai.add_provider("gemini-failover", ProviderConfig::failover(["gemini", "backup"]));
            config.set(ai);
        })
        .create();

    app.scope(async || {
        // 1. Multi-step tool loop + verbatim thought signature replay + structured output + citations...
        let step1_response = json!({
            "id": "int_step1",
            "model": "gemini-4-hydrogen",
            "status": "requires_action",
            "steps": [
                {
                    "type": "thought",
                    "signature": "sig_thought_123",
                    "summary": [{ "type": "text", "text": "Need to check the weather tool." }]
                },
                {
                    "type": "function_call",
                    "id": "fc_weather_1",
                    "name": "lookup_weather",
                    "arguments": { "city": "Austin" }
                }
            ],
            "usage": {
                "total_input_tokens": 20,
                "total_output_tokens": 10,
                "total_thought_tokens": 15,
                "total_cached_tokens": 5
            }
        });
        let step2_response = json!({
            "id": "int_step2",
            "model": "gemini-4-hydrogen",
            "status": "completed",
            "steps": [
                {
                    "type": "model_output",
                    "content": [{
                        "type": "text",
                        "text": r#"{"city":"Austin","note":"78F and sunny"}"#,
                        "annotations": [
                            {
                                "type": "url_citation",
                                "url": "https://weather.example.com/austin",
                                "title": "Austin Forecast"
                            },
                            {
                                "type": "url_citation",
                                "url": "https://weather.example.com/austin",
                                "title": "Duplicate URL"
                            }
                        ]
                    }]
                }
            ],
            "usage": {
                "total_input_tokens": 35,
                "total_output_tokens": 12
            }
        });

        let http_fake = client::fake()
            .with(
                "https://gemini.local.test/v1beta/interactions",
                client::sequence()
                    .push(client::response().json(&step1_response))
                    .push(client::response().json(&step2_response)),
            )
            .prevent_stray_requests();

        /// Look up weather by city.
        #[ai::tool]
        async fn lookup_weather(city: String) -> String {
            format!("{city}: 78F and sunny")
        }

        let response = ai::agent("Return a JSON weather report.")
            .output::<WeatherReport>()
            .provider("gemini")
            .tools(ai::tools![
                lookup_weather,
                ai::tools::web_search(),
                ai::tools::web_fetch(),
                ai::tools::code_execution(),
                ai::tools::file_search(["fileSearchStores/docs"]),
            ])
            .max_tokens(256)
            .temperature(0.2)
            .top_p(0.9)
            .stop_sequences(["STOP"])
            .reasoning(ReasoningEffort::Low)
            .tool_choice(ToolChoice::Required)
            .provider_options(
                ProviderOptions::new()
                    .set("gemini", "labels", json!({ "env": "test" }))
                    .set("gemini", "thinking_budget", json!(1024)),
            )
            .prompt("How is Austin?")
            .await
            .unwrap();

        assert_eq!(response.provider, "gemini");
        assert_eq!(response.model, "gemini-4-hydrogen");
        assert_eq!(
            response.output,
            WeatherReport {
                city: "Austin".into(),
                note: Some("78F and sunny".into()),
            }
        );
        assert_eq!(response.reasoning, "Need to check the weather tool.");
        assert_eq!(response.usage.input_tokens, 55);
        assert_eq!(response.usage.output_tokens, 37);
        assert_eq!(response.usage.reasoning_tokens, Some(15));
        assert_eq!(response.usage.cache_read_input_tokens, Some(5));
        assert_eq!(response.citations.len(), 1);
        assert_eq!(response.citations[0].url, "https://weather.example.com/austin");
        assert_eq!(response.citations[0].title.as_deref(), Some("Austin Forecast"));

        let sent = http_fake.recorded();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0.header("x-goog-api-key"), Some("gem-test-key"));
        assert_eq!(sent[0].0.header("x-tenant"), Some("omega"));

        let req1: Value = serde_json::from_slice(sent[0].0.body()).unwrap();
        assert_eq!(req1["model"], "gemini-4-hydrogen");
        assert_eq!(req1["store"], false);
        assert_eq!(req1["system_instruction"], "Return a JSON weather report.");
        assert_eq!(req1["labels"]["env"], "test");
        assert_eq!(req1["generation_config"]["max_output_tokens"], 256);
        assert_eq!(req1["generation_config"]["thinking_level"], "low");
        assert_eq!(req1["generation_config"]["thinking_budget"], 1024);
        assert_eq!(req1["generation_config"]["tool_choice"], "any");
        assert_eq!(req1["response_format"]["mime_type"], "application/json");
        assert!(req1["response_format"]["schema"].get("additionalProperties").is_none());
        assert_eq!(req1["response_format"]["schema"]["required"], json!(["city"]));
        assert_eq!(req1["response_format"]["schema"]["properties"]["note"]["type"], "string");
        let tool_types: Vec<&str> = req1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.get("type").and_then(Value::as_str))
            .collect();
        assert_eq!(
            tool_types,
            vec![
                "function",
                "google_search",
                "url_context",
                "code_execution",
                "file_search"
            ]
        );

        let req2: Value = serde_json::from_slice(sent[1].0.body()).unwrap();
        assert!(req2.get("previous_interaction_id").is_none());
        let input2 = req2["input"].as_array().unwrap();
        assert_eq!(input2[0]["type"], "user_input");
        assert_eq!(input2[1]["type"], "thought");
        assert_eq!(input2[1]["signature"], "sig_thought_123");
        assert_eq!(input2[2]["type"], "function_call");
        assert_eq!(input2[2]["id"], "fc_weather_1");
        assert_eq!(input2[3]["type"], "function_result");
        assert_eq!(input2[3]["call_id"], "fc_weather_1");
        assert_eq!(input2[3]["result"][0]["text"], "Austin: 78F and sunny");

        drop(http_fake);

        // 2. SSE streaming (`?alt=sse`): reasoning + provider tool + text + citations + usage...
        let sse_body = concat!(
            "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
            "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"text\":\"Checking live search.\"},\"signature\":\"sig_s1\"}}\n\n",
            "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"google_search_result\",\"id\":\"gs_1\"}}\n\n",
            "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
            "data: {\"event_type\":\"step.delta\",\"index\":2,\"delta\":{\"type\":\"text\",\"text\":\"Hello \"}}\n\n",
            "data: {\"event_type\":\"step.delta\",\"index\":2,\"delta\":{\"type\":\"text\",\"text\":\"Gemini!\",\"annotations\":[{\"type\":\"url_citation\",\"url\":\"https://ai.google.dev\",\"title\":\"Gemini Docs\"}]}}\n\n",
            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_sse\",\"model\":\"gemini-4-hydrogen\",\"status\":\"completed\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":4,\"total_thought_tokens\":6}}}\n\n",
        );

        let _sse_fake = client::fake()
            .with(
                "https://gemini.local.test/v1beta/interactions?alt=sse",
                client::response()
                    .header("content-type", "text/event-stream")
                    .body(sse_body),
            )
            .prevent_stray_requests();

        let mut stream = ai::prompt("Stream a greeting").provider("gemini").stream();
        let mut saw_reasoning = String::new();
        let mut saw_text = String::new();
        let mut saw_provider_tool = false;
        let mut saw_citation = false;
        let mut final_resp = None;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                Event::ReasoningDelta { delta, .. } => saw_reasoning.push_str(&delta),
                Event::TextDelta { delta, .. } => saw_text.push_str(&delta),
                Event::ProviderTool { provider, kind, .. } => {
                    assert_eq!(provider, "gemini");
                    assert_eq!(kind, "google_search_result");
                    saw_provider_tool = true;
                }
                Event::Citation(c) => {
                    assert_eq!(c.url, "https://ai.google.dev");
                    saw_citation = true;
                }
                Event::Finished(resp) => final_resp = Some(resp),
                _ => {}
            }
        }
        let final_resp = final_resp.expect("stream should emit Event::Finished");
        assert_eq!(saw_reasoning, "Checking live search.");
        assert_eq!(saw_text, "Hello Gemini!");
        assert!(saw_provider_tool);
        assert!(saw_citation);
        assert_eq!(final_resp.output, "Hello Gemini!");
        assert_eq!(final_resp.usage.output_tokens, 10);

        drop(_sse_fake);

        // 3. Error classification: list-wrapped 400 API_KEY_INVALID & 403 leaked key do NOT fail over;
        //    429 rate limit DOES fail over to `backup`...
        let backup_json = json!({
            "id": "chatcmpl-backup",
            "model": "llama-3.3",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Backup after 429!" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 3, "completion_tokens": 4 }
        });

        let _err_fake = client::fake()
            .with(
                "https://gemini.local.test/v1beta/interactions",
                client::sequence()
                    .push(client::response().status(400).body(
                        r#"[{"error":{"code":400,"message":"API key not valid","details":[{"reason":"API_KEY_INVALID"}]}}]"#,
                    ))
                    .push(client::response().status(403).body(
                        r#"{"error":{"code":403,"message":"Your API key was reported as leaked."}}"#,
                    ))
                    .push(
                        client::response()
                            .status(429)
                            .body(r#"{"error":{"code":429,"message":"Resource has been exhausted"}}"#),
                    ),
            )
            .with(
                "https://backup.local.test/v1/chat/completions",
                client::response().json(&backup_json),
            )
            .prevent_stray_requests();

        let bad_key = ai::prompt("Test bad key")
            .provider("gemini-failover")
            .await
            .unwrap_err();
        assert!(bad_key.to_string().contains("API key not valid"));

        let leaked = ai::prompt("Test leaked key")
            .provider("gemini-failover")
            .await
            .unwrap_err();
        assert!(leaked.to_string().contains("reported as leaked"));

        let failed_over = ai::prompt("Test 429 failover")
            .provider("gemini-failover")
            .await
            .unwrap();
        assert_eq!(failed_over.provider, "backup");
        assert_eq!(failed_over.output, "Backup after 429!");
    })
    .await;
}

/// Refund an order, or the customer's latest order when no ID is given.
#[ai::tool]
async fn refund_order(order_id: Option<u64>) -> Result<String> {
    Ok(format!("Refunded {order_id:?}"))
}

#[tokio::test]
async fn streams_cut_off_before_the_provider_finishes_fail_the_step() {
    let gemini_call = concat!(
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"refund_order\",\"arguments\":{}}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"order_id\\\": 4\"}}\n\n",
    );
    let openai_text = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6.2-sol\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"The capital of\"}\n\n",
    );
    let anthropic_call = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"refund_order\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
    );
    let compatible_text =
        "data: {\"choices\":[{\"delta\":{\"content\":\"The capital of\"},\"finish_reason\":null}]}\n\n";

    test_app()
        .scope(async || {
            let _http = client::fake()
                .with("https://gemini.cut.test/*", client::response().body(gemini_call))
                .with("https://openai.cut.test/*", client::response().body(openai_text))
                .with("https://anthropic.cut.test/*", client::response().body(anthropic_call))
                .with(
                    "https://compatible.cut.test/*",
                    client::response().body(compatible_text),
                )
                .prevent_stray_requests();
            let gemini = Gemini::with_api_key("key").base_url("https://gemini.cut.test/v1beta");
            let openai = OpenAi::with_api_key("key").base_url("https://openai.cut.test/v1");
            let anthropic = Anthropic::with_api_key("key").base_url("https://anthropic.cut.test/v1");
            let compatible = OpenAiCompatible::new("https://compatible.cut.test/v1").default_model("llama-3.3");

            for provider in [
                ProviderTarget::from(gemini),
                openai.into(),
                anthropic.into(),
                compatible.into(),
            ] {
                let mut stream = ai::prompt("Hi").tool(refund_order::tool()).provider(provider).stream();
                let mut error = None;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(Event::ToolCall(call)) => panic!("the cut-off call was requested: {call:?}"),
                        Ok(Event::Finished(response)) => panic!("the stream finished: {response:?}"),
                        Ok(_) => {}
                        Err(cut_off) => error = Some(cut_off),
                    }
                }

                let error = error.expect("the stream should end with an error");
                assert!(error.is::<ai::ProviderError>(), "unexpected error: {error:?}");
            }
        })
        .await;
}

#[tokio::test]
async fn ai_requests_may_outlast_the_http_clients_timeout() {
    use std::time::Duration;

    use laravel::time::ToSpan;

    let slow = Duration::from_millis(400);
    let router = axum::Router::new()
        .route(
            "/responses",
            axum::routing::post(async move |body: String| {
                if body.contains("\"stream\":true") {
                    let event = json!({
                        "type": "response.completed",
                        "response": { "id": "resp_1", "status": "completed", "output": [] }
                    });
                    let events = futures_util::stream::once(async move {
                        tokio::time::sleep(slow).await;
                        Ok::<_, std::convert::Infallible>(format!("data: {event}\n\n"))
                    });
                    return axum::body::Body::from_stream(events);
                }
                tokio::time::sleep(slow).await;
                let output = json!([{ "type": "message", "content": [{ "type": "output_text", "text": "Done." }] }]);
                json!({ "id": "resp_1", "status": "completed", "output": output })
                    .to_string()
                    .into()
            }),
        )
        .route(
            "/images/generations",
            axum::routing::post(async move || {
                tokio::time::sleep(slow).await;
                json!({ "data": [{ "b64_json": "aW1hZ2U=" }] }).to_string()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_services(|app| {
            app.instance(client::Client::new().timeout(100.milliseconds()));
        })
        .create()
        .scope(async || {
            let openai = || OpenAi::with_api_key("key").base_url(&url);
            let prompt = || ai::prompt("Hi").provider(openai()).timeout(2.minutes());

            assert_eq!(prompt().await.unwrap().output, "Done.");
            prompt().stream().finish().await.unwrap();
            ai::image("A donut").provider(openai()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn gemini_replays_the_repaired_tool_call_with_its_result_id() {
    test_app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://gemini.repair.test/*",
                    client::sequence()
                        .push(client::response().json(json!({
                            "status": "requires_action",
                            "steps": [{ "type": "function_call", "name": "refund", "arguments": { "order": 42 }, "signature": "sig" }]
                        })))
                        .push(client::response().json(json!({
                            "status": "completed",
                            "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "Refunded." }] }]
                        }))),
                )
                .prevent_stray_requests();

            ai::prompt("Refund order 42")
                .tool(refund_order::tool())
                .provider(Gemini::with_api_key("key").base_url("https://gemini.repair.test/v1beta"))
                .repair_tool_call(|failed| async move {
                    let mut call = failed.tool_call;
                    call.name = "refund_order".into();
                    call.arguments = json!({ "order_id": 42 });
                    Ok(Some(call))
                })
                .await
                .unwrap();

            let request: Value = serde_json::from_slice(http.recorded()[1].0.body()).unwrap();
            let result = &request["input"][2];
            assert!(result["call_id"].as_str().is_some_and(|id| !id.is_empty()));
            assert_eq!(request["input"][1], json!({
                "type": "function_call", "id": result["call_id"], "name": "refund_order",
                "arguments": { "order_id": 42 }, "signature": "sig"
            }));
        })
        .await;
}

#[tokio::test]
async fn gemini_tool_calls_with_unparsable_arguments_do_not_run() {
    let call = concat!(
        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"refund_order\",\"arguments\":{}}}\n\n",
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"order_id\\\": 4\"}}\n\n",
        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_1\",\"status\":\"requires_action\"}}\n\n",
    );
    let answer = concat!(
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"Which order?\"}}\n\n",
        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_2\",\"status\":\"completed\"}}\n\n",
    );

    test_app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://gemini.args.test/*",
                    client::sequence()
                        .push(client::response().body(call))
                        .push(client::response().body(answer)),
                )
                .prevent_stray_requests();

            let response = ai::prompt("Refund my order")
                .tool(refund_order::tool())
                .provider(Gemini::with_api_key("key").base_url("https://gemini.args.test/v1beta"))
                .stream()
                .finish()
                .await
                .unwrap();

            assert_eq!(response.output, "Which order?");
            let result = &response.steps[0].tool_results[0];
            assert!(result.failed, "the tool ran: {result:?}");
            assert_eq!(result.arguments, json!("{\"order_id\": 4"));

            let replayed: Value = serde_json::from_slice(http.recorded()[1].0.body()).unwrap();
            assert_eq!(replayed["input"][1]["type"], "function_call");
            assert_eq!(replayed["input"][1]["arguments"], json!({}));
        })
        .await;
}

#[tokio::test]
async fn tool_calls_cut_off_by_the_token_limit_do_not_run() {
    #[derive(Debug, Serialize, Deserialize, Schema)]
    struct Refund {
        summary: String,
    }

    // Each reply reaches the token limit before the call's arguments are written...
    let anthropic_call = json!({ "type": "tool_use", "id": "call_1", "name": "refund_order", "input": {} });
    let anthropic = |stop_reason: &str| {
        (
            json!({ "id": "msg_1", "stop_reason": stop_reason, "content": [anthropic_call] }),
            vec![
                json!({ "type": "content_block_start", "index": 0, "content_block": anthropic_call }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({ "type": "message_delta", "delta": { "stop_reason": stop_reason } }),
                json!({ "type": "message_stop" }),
            ],
        )
    };
    let openai_call =
        json!({ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "refund_order", "arguments": "" });
    let openai_reply = json!({
        "id": "resp_1", "status": "incomplete", "incomplete_details": { "reason": "max_output_tokens" },
        "output": [openai_call],
    });
    let openai_events = vec![
        json!({ "type": "response.output_item.added", "item": openai_call }),
        json!({ "type": "response.output_item.done", "item": openai_call }),
        json!({ "type": "response.incomplete", "response": openai_reply }),
    ];
    let chat_calls = json!([{ "index": 0, "id": "call_1", "function": { "name": "refund_order", "arguments": "" } }]);
    let chat =
        |message: &str| json!({ "choices": [{ message: { "tool_calls": chat_calls }, "finish_reason": "length" }] });
    let gemini_call = json!({ "type": "function_call", "id": "call_1", "name": "refund_order", "arguments": {} });
    let gemini_events = vec![
        json!({ "event_type": "step.start", "index": 0, "step": gemini_call }),
        json!({ "event_type": "interaction.completed", "interaction": { "id": "int_1", "status": "incomplete" } }),
    ];

    let url = "https://cut-off.test/v1";
    let anthropic_provider = || ProviderTarget::from(Anthropic::with_api_key("key").base_url(url));
    let cases = [
        ("anthropic", anthropic_provider(), anthropic("max_tokens")),
        (
            "anthropic context window",
            anthropic_provider(),
            anthropic("model_context_window_exceeded"),
        ),
        (
            "openai",
            OpenAi::with_api_key("key").base_url(url).into(),
            (openai_reply, openai_events),
        ),
        (
            "openai compatible",
            OpenAiCompatible::new(url).default_model("llama-3.3").into(),
            (chat("message"), vec![chat("delta")]),
        ),
        (
            "gemini",
            Gemini::with_api_key("key").base_url(url).into(),
            (
                json!({ "id": "int_1", "status": "incomplete", "steps": [gemini_call] }),
                gemini_events,
            ),
        ),
    ];

    test_app()
        .scope(async || {
            for (case, provider, (reply, events)) in cases {
                let sse: Vec<String> = events.iter().map(|event| format!("data: {event}\n\n")).collect();
                let http = client::fake()
                    .with(
                        "https://cut-off.test/*",
                        client::sequence()
                            .push(client::response().json(&reply))
                            .push(client::response().status(500))
                            .push(client::response().body(sse.concat()))
                            .push(client::response().status(500)),
                    )
                    .prevent_stray_requests();
                let steps = Arc::new(Mutex::new(Vec::new()));
                let prompt = || {
                    let steps = Arc::clone(&steps);
                    ai::prompt("Refund order 4")
                        .output::<Refund>()
                        .tool(refund_order::tool())
                        .provider(provider.clone())
                        .on_step_finish(move |step| {
                            steps.lock().unwrap().push(step.clone());
                            std::future::ready(())
                        })
                };

                // The empty reply isn't a `Refund`, so the agent asks again, which fails here...
                assert!(prompt().await.is_err(), "{case}");
                let mut stream = prompt().stream();
                let mut errors = Vec::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(Event::ToolCall(call)) => panic!("{case}: the cut-off call was requested: {call:?}"),
                        Ok(Event::ToolInputError { id, .. }) => errors.push(id),
                        _ => {}
                    }
                }
                assert_eq!(errors, ["call_1"], "{case}");

                let steps = steps.lock().unwrap();
                assert_eq!(steps.len(), 2, "{case}");
                for step in steps.iter() {
                    assert_eq!(step.finish_reason, ai::FinishReason::Length, "{case}");
                    assert!(
                        step.tool_calls.is_empty() && step.tool_results.is_empty(),
                        "{case}: {step:?}"
                    );
                }

                for (request, _) in [&http.recorded()[1], &http.recorded()[3]] {
                    let body: Value = serde_json::from_slice(request.body()).unwrap();
                    assert!(body.get("previous_response_id").is_none(), "{case}: {body}");
                    let history = body.get("input").or_else(|| body.get("messages")).unwrap();
                    assert_eq!(history.as_array().unwrap().len(), 2, "{case}: {history}");
                    assert!(!history.to_string().contains("call_1"), "{case}: {history}");
                }
            }
        })
        .await;
}

#[tokio::test]
async fn openai_compatible_streams_keep_parallel_tool_calls_apart() {
    let paris = r#"{"city":"Paris"}"#;
    let rome = r#"{"city":"Rome"}"#;
    let whole =
        |id: &str, arguments: &str| json!({ "id": id, "function": { "name": "weather", "arguments": arguments } });
    let at_index = |index: u64, mut tool_call: Value| {
        tool_call["index"] = json!(index);
        tool_call
    };
    let continuation = |arguments: &str| json!({ "function": { "arguments": arguments } });

    let streams = [
        ("no index", vec![whole("call_a", paris), whole("call_b", rome)]),
        (
            "one shared index",
            vec![at_index(0, whole("call_a", paris)), at_index(0, whole("call_b", rome))],
        ),
        (
            "continuations without an index or ID",
            vec![
                whole("call_a", ""),
                continuation(paris),
                whole("call_b", ""),
                continuation(rome),
            ],
        ),
        (
            "interleaved continuations with only an index",
            vec![
                at_index(0, whole("call_a", "")),
                at_index(1, whole("call_b", "")),
                at_index(1, continuation(rome)),
                at_index(0, continuation(paris)),
            ],
        ),
    ];

    test_app()
        .scope(async || {
            for (case, tool_calls) in streams {
                let mut chunks: Vec<String> = tool_calls
                    .iter()
                    .map(|tool_call| {
                        let chunk = json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [tool_call] } }] });
                        format!("data: {chunk}\n\n")
                    })
                    .collect();
                chunks.push(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".into(),
                );
                chunks.push("data: [DONE]\n\n".into());
                let _http = client::fake()
                    .with("https://parallel.llm.test/*", client::response().body(chunks.concat()))
                    .prevent_stray_requests();

                let mut stream = ai::prompt("What is the weather in Paris and in Rome?")
                    .tool(Tool::client(
                        "weather",
                        "The weather in a city.",
                        json!({ "type": "object" }),
                    ))
                    .provider(OpenAiCompatible::new("https://parallel.llm.test/v1").default_model("llama-3.3"))
                    .stream();
                let mut started = Vec::new();
                let mut calls = Vec::new();
                while let Some(event) = stream.next().await {
                    match event.unwrap() {
                        Event::ToolInputStart { id, .. } => started.push(id),
                        Event::ToolInputDelta { id, .. } => {
                            assert!(started.contains(&id), "{case}: `{id}` streamed input before it started");
                        }
                        Event::ToolCall(call) => calls.push((call.id, call.arguments)),
                        _ => {}
                    }
                }

                assert_eq!(started, ["call_a", "call_b"], "{case}");
                assert_eq!(
                    calls,
                    [
                        ("call_a".to_owned(), json!({ "city": "Paris" })),
                        ("call_b".to_owned(), json!({ "city": "Rome" })),
                    ],
                    "{case}"
                );
            }
        })
        .await;
}

#[tokio::test]
async fn runtime_byok_providers_failover_custom_instances_and_fakes() {
    let app = test_app();

    app.scope(async || {
        let anthropic_ok = |text: &str| {
            json!({
                "id": "msg_byok",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": [{ "type": "text", "text": text }],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 5, "output_tokens": 4 }
            })
        };
        let gemini_ok = |text: &str| {
            json!({
                "id": "int_byok",
                "model": "gemini-4-hydrogen",
                "status": "completed",
                "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": text }] }],
                "usage": { "total_input_tokens": 5, "total_output_tokens": 4 }
            })
        };
        let groq_ok = json!({
            "id": "chatcmpl-groq",
            "model": "llama-3.3-70b",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Hello from Groq BYOK" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 4, "completion_tokens": 4 }
        });

        let http_fake = client::fake()
            .with(
                "https://byok-anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().json(anthropic_ok("Tenant A reply")))
                    .push(client::response().json(anthropic_ok("Tenant B reply")))
                    .push(
                        client::response()
                            .status(429)
                            .body(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#),
                    ),
            )
            .with(
                "https://byok-gemini.test/v1beta/interactions",
                client::sequence()
                    .push(client::response().json(gemini_ok("Gemini BYOK direct")))
                    .push(client::response().json(gemini_ok("Gemini BYOK failover")))
                    .push(client::response().json(json!({
                        "id": "int_agent_1",
                        "model": "gemini-4-hydrogen",
                        "status": "requires_action",
                        "steps": [{
                            "type": "function_call",
                            "id": "fc_tenant_1",
                            "name": "ping_tenant",
                            "arguments": {}
                        }],
                        "usage": { "total_input_tokens": 5, "total_output_tokens": 3 }
                    })))
                    .push(client::response().json(gemini_ok("Tenant agent done"))),
            )
            .with(
                "https://byok-groq.test/v1/chat/completions",
                client::response().json(&groq_ok),
            )
            .prevent_stray_requests();

        // 1. Per-request BYOK keys are ephemeral and never leak across tenants...
        let a = ai::prompt("Hi")
            .provider(Anthropic::with_api_key("key-tenant-a").base_url("https://byok-anthropic.test/v1"))
            .await
            .unwrap();
        let b = ai::prompt("Hi")
            .provider(Anthropic::with_api_key("key-tenant-b").base_url("https://byok-anthropic.test/v1"))
            .await
            .unwrap();
        assert_eq!(a.output, "Tenant A reply");
        assert_eq!(b.output, "Tenant B reply");

        // 2. Runtime Gemini BYOK + OpenAI-compatible with custom display name...
        let gem = ai::prompt("Hi Gemini")
            .provider(Gemini::with_api_key("key-gemini-1").base_url("https://byok-gemini.test/v1beta"))
            .await
            .unwrap();
        assert_eq!(gem.provider, "gemini");
        assert_eq!(gem.output, "Gemini BYOK direct");

        let groq = ai::prompt("Hi Groq")
            .provider(
                ProviderTarget::from(
                    OpenAiCompatible::new("https://byok-groq.test/v1")
                        .api_key("key-groq-1")
                        .default_model("llama-3.3-70b"),
                )
                .with_name("groq"),
            )
            .await
            .unwrap();
        assert_eq!(groq.provider, "groq");
        assert_eq!(groq.output, "Hello from Groq BYOK");

        // 3. Heterogeneous runtime failover: Anthropic BYOK (429) -> Gemini BYOK with `Model::Balanced`...
        let failover_resp = ai::prompt("Hi failover")
            .provider(Anthropic::with_api_key("key-primary").base_url("https://byok-anthropic.test/v1"))
            .fallback(Gemini::with_api_key("key-fallback-gem").base_url("https://byok-gemini.test/v1beta"))
            .model(Model::Balanced)
            .await
            .unwrap();
        assert_eq!(failover_resp.provider, "gemini");
        assert_eq!(failover_resp.model, "gemini-4-hydrogen");
        assert_eq!(failover_resp.output, "Gemini BYOK failover");

        // 4. Stateful agent carrying a tenant's BYOK key keeps that key across a multi-step tool loop...
        struct TenantGeminiAgent {
            api_key: String,
        }

        /// Return pong.
        #[ai::tool]
        async fn ping_tenant() -> &'static str {
            "pong"
        }

        impl Agent for TenantGeminiAgent {
            type Output = String;

            fn instructions(&self) -> String {
                "Call ping_tenant then reply.".into()
            }

            fn options(&self) -> AgentOptions {
                AgentOptions::default()
                    .provider(Gemini::with_api_key(&self.api_key).base_url("https://byok-gemini.test/v1beta"))
            }

            fn tools(&self) -> Tools<Self> {
                ai::tools![ping_tenant]
            }
        }

        let agent_resp = TenantGeminiAgent {
            api_key: "key-agent-loop".into(),
        }
        .prompt("Run ping")
        .await
        .unwrap();
        assert_eq!(agent_resp.output, "Tenant agent done");
        assert_eq!(agent_resp.steps.len(), 2);

        let sent = http_fake.recorded();
        assert_eq!(sent[0].0.header("x-api-key"), Some("key-tenant-a"));
        assert_eq!(sent[1].0.header("x-api-key"), Some("key-tenant-b"));
        assert_eq!(sent[2].0.header("x-goog-api-key"), Some("key-gemini-1"));
        assert_eq!(sent[3].0.header("authorization"), Some("Bearer key-groq-1"));
        assert_eq!(sent[4].0.header("x-api-key"), Some("key-primary"));
        assert_eq!(sent[5].0.header("x-goog-api-key"), Some("key-fallback-gem"));
        assert_eq!(sent[6].0.header("x-goog-api-key"), Some("key-agent-loop"));
        assert_eq!(sent[7].0.header("x-goog-api-key"), Some("key-agent-loop"));

        // Verify `Model::Balanced` resolved to each provider's balanced/default model across failover...
        let ant_failover_body: Value = serde_json::from_slice(sent[4].0.body()).unwrap();
        assert_eq!(ant_failover_body["model"], "claude-sonnet-5-5");
        let gem_failover_body: Value = serde_json::from_slice(sent[5].0.body()).unwrap();
        assert_eq!(gem_failover_body["model"], "gemini-4-hydrogen");

        assert_eq!(
            ProviderConfig::from(OpenAi::default())
                .resolve_model(Some(&Model::Balanced))
                .as_deref(),
            Some("gpt-6.2-sol")
        );
        assert_eq!(
            ProviderConfig::from(OpenAi::default())
                .resolve_model(Some(&Model::Cheapest))
                .as_deref(),
            Some("gpt-6-luna")
        );
        assert_eq!(
            ProviderConfig::from(OpenAi::default())
                .resolve_model(Some(&Model::Smartest))
                .as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(
            ProviderConfig::from(Gemini::default())
                .resolve_model(Some(&Model::Cheapest))
                .as_deref(),
            Some("gemini-3.5-flash-lite")
        );
        assert_eq!(
            ProviderConfig::from(LaravelCloud::default())
                .resolve_model(Some(&Model::Balanced))
                .as_deref(),
            Some("anthropic/claude-sonnet-5-5")
        );
        assert_eq!(
            ProviderConfig::from(LaravelCloud::default())
                .resolve_model(Some(&Model::Cheapest))
                .as_deref(),
            Some("anthropic/claude-haiku-5-5")
        );
        assert_eq!(
            ProviderConfig::from(LaravelCloud::default())
                .resolve_model(Some(&Model::Smartest))
                .as_deref(),
            Some("anthropic/claude-fable-5-2")
        );

        drop(http_fake);

        // 5. Direct runtime `TextProvider` instance via `ai::custom_provider` and `ProviderTarget::custom_named`...
        let custom_reply = ai::prompt("Runtime instance")
            .provider(
                ProviderTarget::custom_named(
                    "in-memory",
                    EchoDriver {
                        prefix: "RUNTIME".into(),
                    },
                )
                .with_default_model("echo-1"),
            )
            .await
            .unwrap();
        assert_eq!(custom_reply.provider, "in-memory");
        assert_eq!(custom_reply.model, "echo-1");
        assert_eq!(custom_reply.output, "RUNTIME: Runtime instance");

        let default_custom = ai::prompt("Hello")
            .provider(ai::custom_provider(EchoDriver {
                prefix: "DIRECT".into(),
            }))
            .model(Model::Named("direct-1".into()))
            .await
            .unwrap();
        assert_eq!(default_custom.provider, "custom");
        assert_eq!(default_custom.model, "direct-1");
        assert_eq!(default_custom.output, "DIRECT: Hello");

        // 6. `ai::fake()` still intercepts runtime BYOK calls cleanly without hitting the network...
        let fake = ai::fake().reply::<AnonymousAgent>("Faked BYOK reply");
        let faked = ai::prompt("Should stay local")
            .provider(Gemini::with_api_key("unused-live-key"))
            .await
            .unwrap();
        assert_eq!(faked.output, "Faked BYOK reply");
        assert_eq!(faked.provider, "gemini");
        fake.assert_prompted::<AnonymousAgent>(|p| p.provider == "gemini");
    })
    .await;
}

struct EchoDriver {
    prefix: String,
}

impl TextProvider for EchoDriver {
    async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
        let last = request.messages.last().map(Message::text).unwrap_or_default();
        let reply = format!("{}: {last}", self.prefix);
        let resp = StepResponse::text(reply.clone(), &request.provider, &request.model);
        let events = vec![
            Ok(StepEvent::TextStart { id: "t0".into() }),
            Ok(StepEvent::TextDelta {
                id: "t0".into(),
                delta: reply,
            }),
            Ok(StepEvent::TextEnd { id: "t0".into() }),
            Ok(StepEvent::Finish(resp)),
        ];
        Ok(Box::pin(futures_util::stream::iter(events)))
    }
}

#[tokio::test]
async fn custom_provider_driver_registered_via_app_ai_extend() {
    #[derive(Debug)]
    struct EchoSettings {
        prefix: String,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai {
                default: "echo".into(),
                ..Default::default()
            };
            ai_cfg.add_provider(
                "echo",
                ProviderConfig::custom("echo-driver")
                    .default_model("echo-v1")
                    .settings(EchoSettings { prefix: "ECHO".into() }),
            );
            config.set(ai_cfg);
        })
        .with_services(|app| {
            app.ai().extend("echo-driver", |_container, def| async move {
                let prefix = def
                    .settings::<EchoSettings>()
                    .map(|s| s.prefix.clone())
                    .unwrap_or_default();
                Ok(EchoDriver { prefix })
            });
        })
        .create();

    app.scope(async || {
        let response = ai::prompt("ping").await.unwrap();
        assert_eq!(response.output, "ECHO: ping");
        assert_eq!(response.model, "echo-v1");
    })
    .await;
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn database_conversations_persist_turns_and_enforce_ownership() {
    use laravel::config::database::ConnectionConfig;
    use laravel::time::ToSpan;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        #[laravel::model::model]
        struct ConversationUser {
            id: i64,
            name: String,
        }

        laravel::db::transaction(async |tx| {
            ai_tables_migration::migrate(tx).await?;
            tx.schema()
                .create("conversation_users", |table| {
                    table.id();
                    table.string("name");
                })
                .await
        })
        .await
        .unwrap();

        let alice = ConversationUser::create().name("Alice").await.unwrap();
        let bob = ConversationUser::create().name("Bob").await.unwrap();

        /// Look up a user's name from the database directly inside a tool.
        #[ai::tool]
        async fn lookup_user_name(user_id: i64) -> Result<String> {
            let user = ConversationUser::find_or_fail(user_id).await?;
            Ok(user.name)
        }

        let _fake = ai::fake()
            .script::<AnonymousAgent>([
                Reply::call("lookup_user_name", json!({ "user_id": alice.id })),
                Reply::text("Nice to meet you, Alice!"),
            ])
            .reply::<AnonymousAgent>("Your name is Alice.");

        // Turn 1: start a new conversation by passing `&alice` directly and query the DB from a tool...
        let turn1 = ai::agent("Remember the user's name.")
            .for_user(&alice)
            .meta(json!({ "ticket_id": 42 }))
            .prompt("Hi, I'm Alice.")
            .tool(lookup_user_name::tool())
            .await
            .unwrap();
        assert_eq!(turn1.steps[0].tool_results[0].output, ToolOutput::Text("Alice".into()));
        let conv_id = turn1.conversation_id.clone().expect("conversation ID returned");

        #[derive(laravel::db::FromRow)]
        struct StoredTurnMeta {
            status: String,
            usage: Option<String>,
            meta: Option<String>,
        }
        let assistant_row = laravel::db::table("agent_conversation_messages")
            .select(["status", "usage", "meta"])
            .filter(laravel::db::col("conversation_id").eq(conv_id.as_str()))
            .filter(laravel::db::col("role").eq("assistant"))
            .order_by(laravel::db::col("id").desc())
            .first::<StoredTurnMeta>()
            .await
            .unwrap()
            .expect("assistant message stored");
        assert_eq!(assistant_row.status, "completed");
        assert!(assistant_row.usage.is_some());
        let assistant_meta: serde_json::Value = serde_json::from_str(assistant_row.meta.as_deref().unwrap()).unwrap();
        assert_eq!(assistant_meta["ticket_id"], 42);
        assert!(assistant_meta["provider"].is_string());
        assert!(assistant_meta["model"].is_string());

        // Turn 2: continue the same conversation and verify prior messages were loaded...
        let turn2 = ai::agent("Remember the user's name.")
            .for_user(&alice)
            .continue_conversation(&conv_id)
            .prompt("What is my name?")
            .await
            .unwrap();
        assert_eq!(turn2.conversation_id.as_deref(), Some(conv_id.as_str()));
        assert!(
            turn2.messages.iter().any(|m| m.text().contains("Hi, I'm Alice.")),
            "expected turn 1 history to be loaded: {:?}",
            turn2.messages
        );

        // Ownership check: Bob (or a different `(type, id)` tuple) gets 404...
        let err = ai::agent("Remember the user's name.")
            .for_user(&bob)
            .continue_conversation(&conv_id)
            .prompt("Steal history")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        let tuple_err = ai::agent("Remember the user's name.")
            .for_user(("conversation_user", 999))
            .continue_conversation(&conv_id)
            .prompt("Steal history")
            .await
            .unwrap_err();
        assert_eq!(tuple_err.status(), StatusCode::NOT_FOUND);
        assert_eq!(conv_id.len(), 36, "conversation ID should be a UUIDv7 string");

        // Turn 3: `max_conversation_messages(2)` limits loaded history to the latest 2 messages...
        let turn3 = ai::agent("Remember the user's name.")
            .for_user(&alice)
            .continue_conversation(&conv_id)
            .max_conversation_messages(2)
            .prompt("Follow-up")
            .await
            .unwrap();
        assert!(
            !turn3.messages.iter().any(|m| m.text().contains("Hi, I'm Alice.")),
            "expected old turn 1 message to be excluded by max_conversation_messages: {:?}",
            turn3.messages
        );
        assert!(
            turn3.messages.iter().any(|m| m.text().contains("What is my name?")),
            "expected recent turn 2 message to be included: {:?}",
            turn3.messages
        );

        // Pruning: recent conversation is kept; backdated conversation + messages are deleted...
        assert_eq!(ai::prune_conversations(30.days()).await.unwrap(), 0);
        let old = laravel::now().timestamp() - jiff::SignedDuration::from_hours(40 * 24);
        laravel::db::table("agent_conversations")
            .filter(laravel::db::col("id").eq(conv_id.as_str()))
            .update(laravel::db::values! { updated_at: old })
            .await
            .unwrap();
        assert_eq!(ai::prune_conversations(30.days()).await.unwrap(), 1);
        let remaining_messages = laravel::db::table("agent_conversation_messages")
            .filter(laravel::db::col("conversation_id").eq(conv_id.as_str()))
            .count()
            .await
            .unwrap();
        assert_eq!(remaining_messages, 0);

        // Per-step durability: if step 0 succeeds (tool call + tool result) and step 1 fails,
        // the user prompt, step 0 assistant message, and tool result are already persisted...
        drop(_fake);
        let _failing_fake = ai::fake()
            .script::<AnonymousAgent>([Reply::call("lookup_user_name", json!({ "user_id": alice.id }))])
            .prevent_stray_prompts();

        let failed = ai::agent("Remember the user's name.")
            .for_user(&alice)
            .prompt("Crash on step 1")
            .tool(lookup_user_name::tool())
            .prepare_step(|step| async move {
                if step.number == 1 {
                    return Err(laravel::Error::msg("provider unavailable"));
                }
                Ok(step)
            })
            .await;
        assert!(failed.is_err(), "step 1 should fail");

        let persisted_after_crash = laravel::db::table("agent_conversation_messages").count().await.unwrap();
        assert_eq!(
            persisted_after_crash, 3,
            "user prompt + step 0 assistant message + step 0 tool result should already be persisted"
        );
    })
    .await;
}

/// Multiply two integers without returning a `Result`.
#[ai::tool]
async fn multiply_infallible(a: i64, b: i64) -> i64 {
    a * b
}

/// Return a raw `ToolOutput` without returning a `Result`.
#[ai::tool]
async fn raw_tool_output(label: String) -> ToolOutput {
    ToolOutput::Text(format!("raw:{label}"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct QuickScore {
    score: u8,
}

#[derive(Clone, Default)]
struct TagModelMiddleware;

impl Middleware for TagModelMiddleware {
    async fn handle(&self, step: PendingStep, next: Next) -> Result<StepResult> {
        next.run(step.with_model("tagged-model")).await
    }
}

#[ai::agent(
    instructions = "Score the pitch cleanly.",
    output = QuickScore,
    tools = [multiply_infallible, raw_tool_output, ai::tools::web_search()],
    middleware = [TagModelMiddleware],
    max_steps = 4,
)]
struct DeclarativeScorer;

#[ai::agent(instructions = "Reply plainly.")]
struct PlainResponder;

#[tokio::test]
async fn ergonomics_declarative_agent_infallible_tools_single_items_and_typed_fake() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/ask", async || PlainResponder.prompt("Say hi").await);
                route.get("/score", async || DeclarativeScorer.prompt("Score it").await);
                route.get("/approval", async || {
                    ai::agent("Approve me")
                        .tool(
                            Tool::dynamic(
                                "wire_transfer",
                                "Wire money.",
                                json!({ "type": "object" }),
                                |_ctx, _args| async move { Ok(ToolOutput::Text("sent".into())) },
                            )
                            .require_approval("Needs manager approval."),
                        )
                        .prompt("Send it")
                        .await
                });
            });
        })
        .create();

    app.scope(async || {
        // 1. Declarative struct `#[ai::agent]` compiles with `instructions`, `output`, mixed `tools`,
        //    `middleware`, and runs infallible `#[ai::tool]` functions returning `i64` and `ToolOutput`...
        let scorer_fake = DeclarativeScorer::fake().script([
            Reply::calls(vec![
                ("multiply_infallible".into(), json!({ "a": 6, "b": 7 })),
                ("raw_tool_output".into(), json!({ "label": "ok" })),
            ]),
            Reply::output(QuickScore { score: 95 }),
        ]);

        // Separate typed fake for `PlainResponder` coexists without clobbering `scorer_fake`...
        let plain_fake = PlainResponder::fake().reply("Hello from Laravel!");

        let scored = DeclarativeScorer.prompt("Evaluate").await.unwrap();
        assert_eq!(scored.output, QuickScore { score: 95 });
        assert_eq!(scored.model, "tagged-model");
        assert_eq!(scored.steps[0].tool_results[0].output, ToolOutput::Json(json!(42)));
        assert_eq!(
            scored.steps[0].tool_results[1].output,
            ToolOutput::Text("raw:ok".into())
        );
        scorer_fake.assert_prompted_times(1);
        scorer_fake.assert_tool_called("multiply_infallible");
        scorer_fake.assert_tool_called("raw_tool_output");

        // 2. `Response<String>` implements `Display` and `AsRef<str>`...
        let plain = PlainResponder.prompt("Hi").await.unwrap();
        assert_eq!(plain.as_ref(), "Hello from Laravel!");
        assert_eq!(format!("{plain}"), "Hello from Laravel!");
        plain_fake.assert_prompted(|p| p.text().contains("Hi"));

        // 3. Single-item `.tool(..)`, `.stop_when(Stop::..)`, `.middleware(Single)`, and `step.without_any_tools()`...
        let _anon_fake = AnonymousAgent::<String>::fake().script([
            Reply::call("multiply_infallible", json!({ "a": 3, "b": 4 })),
            Reply::text("Done"),
        ]);
        let single = ai::agent("Math.")
            .tool(multiply_infallible::tool())
            .stop_when(Stop::on_tool_call("multiply_infallible"))
            .middleware(TagModelMiddleware)
            .prepare_step(|step| async move {
                if step.number >= 1 {
                    return Ok(step.without_any_tools());
                }
                Ok(step)
            })
            .prompt("Compute")
            .await
            .unwrap();
        assert_eq!(single.stopped_by, StoppedBy::StopCondition);
        assert_eq!(single.model, "tagged-model");
        assert_eq!(single.steps[0].tool_results[0].output, ToolOutput::Json(json!(12)));

        // 4. `Response<T>` as `IntoResponse` (text -> 200 text/plain, struct -> 200 JSON, approval -> 202 JSON)...
        let _plain_http = PlainResponder::fake().reply("Direct HTTP text");
        let _score_http = DeclarativeScorer::fake().reply(QuickScore { score: 88 });
        let _approval_http = AnonymousAgent::<String>::fake().script([Reply::call("wire_transfer", json!({}))]);

        let text_resp = app.get("/ask").await;
        text_resp.assert_ok();
        assert_eq!(text_resp.text(), "Direct HTTP text");

        let json_resp = app.get("/score").await;
        json_resp.assert_ok();
        assert_eq!(json_resp.json(), json!({ "score": 88 }));

        let approval_resp = app.get("/approval").await;
        assert_eq!(approval_resp.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value = approval_resp.json();
        assert_eq!(body["status"], "awaiting_approval");
        assert_eq!(body["pending_approvals"][0]["tool"], "wire_transfer");
    })
    .await;
}

#[derive(Default)]
struct LiveMathAgent;

/// Add two integers and return their exact sum.
#[ai::tool]
async fn add_numbers(a: i64, b: i64) -> Result<i64> {
    Ok(a + b)
}

/// Issue a simulated refund (requires approval).
#[ai::tool(approve)]
async fn approve_demo_refund(order_id: u64) -> Result<String> {
    Ok(format!("Refunded order #{order_id}."))
}

#[ai::agent]
impl Agent for LiveMathAgent {
    fn instructions(&self) -> String {
        "Always use your tools when asked to compute sums or issue refunds. Keep replies brief.".into()
    }

    fn tools(&self) -> Tools<Self> {
        ai::tools![add_numbers, approve_demo_refund]
    }
}

#[tokio::test]
#[ignore = "requires live OPENAI_API_KEY"]
async fn live_openai_responses_end_to_end() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY must be set");
    let model = std::env::var("OPENAI_TEST_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            let mut ai_cfg = Ai {
                default: "openai".into(),
                ..Default::default()
            };
            let openai = OpenAi {
                api_key: Some(api_key),
                default_model: model,
                ..Default::default()
            };
            ai_cfg.add_provider("openai", openai);
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // 1. Plain text generation...
        let plain = ai::prompt("Reply with the single word: pong")
            .await
            .expect("plain generation");
        println!("[plain] output={:?} usage={:?}", plain.output, plain.usage);
        assert!(plain.output.to_ascii_lowercase().contains("pong"));
        assert!(plain.usage.input_tokens > 0 && plain.usage.output_tokens > 0);

        // 2. Streaming text generation...
        let mut stream = ai::prompt("Count from 1 to 5 separated by spaces.").stream();
        let mut deltas = 0usize;
        let mut streamed_text = String::new();
        let mut final_resp = None;
        while let Some(event) = stream.next().await {
            match event.expect("stream event") {
                Event::TextDelta { delta, .. } => {
                    deltas += 1;
                    streamed_text.push_str(&delta);
                }
                Event::Finished(resp) => final_resp = Some(resp),
                _ => {}
            }
        }
        let streamed_resp = final_resp.expect("stream finished");
        println!(
            "[stream] deltas={deltas} text={:?} usage={:?}",
            streamed_text, streamed_resp.usage
        );
        assert!(deltas >= 1);
        assert!(streamed_text.contains('1') && streamed_text.contains('5'));

        // 3. Strict structured output...
        let structured = ai::agent("Classify support tickets into JSON.")
            .output::<TicketTriage>()
            .prompt("Checkout is completely broken for all users with HTTP 500 errors.")
            .await
            .expect("structured output");
        println!("[structured] output={:?}", structured.output);
        assert!(structured.output.confidence <= 100);
        assert!(structured.output.summary.len() >= 3);

        // 4. Multi-step tool call (tests Responses API function_call + function_call_output continuation)...
        let tool_run = LiveMathAgent
            .prompt("Use add_numbers to compute 1337 + 4201, then state the result.")
            .await
            .expect("tool run");
        println!("[tool] steps={} output={:?}", tool_run.steps.len(), tool_run.output);
        assert!(tool_run.steps.len() >= 2, "expected tool call step + final answer step");
        assert!(tool_run.output.contains("5538"), "output: {}", tool_run.output);

        // 5. Tool approval pause and resume...
        let paused = LiveMathAgent
            .prompt("Please call approve_demo_refund for order 77.")
            .await
            .expect("approval pause");
        println!(
            "[approval-pause] stopped_by={:?} pending={:?}",
            paused.stopped_by, paused.pending_approvals
        );
        assert!(paused.is_awaiting_approval());
        assert_eq!(paused.pending_approvals[0].tool, "approve_demo_refund");

        let resumed = LiveMathAgent
            .resume_approvals(paused.messages, Decisions::approve_all())
            .await
            .expect("approval resume");
        println!("[approval-resume] output={:?}", resumed.output);
        assert_eq!(resumed.stopped_by, StoppedBy::Model);
        assert!(resumed.output.contains("77"), "output: {}", resumed.output);
    })
    .await;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct LiveNestedReport {
    /// Short title of the report.
    #[validate(min_length = 2)]
    title: String,
    /// Structured metadata block.
    meta: LiveMeta,
    /// Action items identified.
    #[validate(min_items = 1)]
    items: Vec<LiveActionItem>,
    /// Optional reviewer note.
    reviewer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct LiveMeta {
    severity: Priority,
    #[validate(min = 1, max = 10)]
    score: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
struct LiveActionItem {
    owner: String,
    action: String,
}

#[derive(Default)]
struct LiveGauntletAgent {
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

/// Fetch the stock price for a ticker symbol.
#[ai::tool]
async fn get_price(agent: &LiveGauntletAgent, symbol: String) -> Result<Value> {
    agent.calls.lock().unwrap().push(format!("price:{symbol}"));
    match symbol.to_ascii_uppercase().as_str() {
        "ACME" => Ok(json!({ "symbol": "ACME", "price_usd": 125 })),
        "GLOBEX" => Ok(json!({ "symbol": "GLOBEX", "price_usd": 275 })),
        other => Err(laravel::abort_with(
            404,
            format!("Ticker `{other}` not found. Try `ACME` instead."),
        )),
    }
}

/// Fetch the company headquarters for a ticker symbol.
#[ai::tool]
async fn get_hq(agent: &LiveGauntletAgent, symbol: String) -> Result<Value> {
    agent.calls.lock().unwrap().push(format!("hq:{symbol}"));
    Ok(json!({ "symbol": symbol, "city": "Denver" }))
}

/// Simulate a 500 internal error (must be masked from the model).
#[ai::tool]
async fn broken_backend(agent: &LiveGauntletAgent, query: String) -> Result<String> {
    agent.calls.lock().unwrap().push(format!("broken:{query}"));
    Err(Error::msg("SECRET_DB_TOKEN_XYZ_999 failed"))
}

/// Place a trade (requires human approval when shares > 10).
#[ai::tool(approve = needs_trade_approval)]
async fn place_trade(agent: &LiveGauntletAgent, symbol: String, shares: u64) -> Result<String> {
    agent.calls.lock().unwrap().push(format!("trade:{symbol}:{shares}"));
    Ok(format!("Bought {shares} shares of {symbol}."))
}

fn needs_trade_approval(_agent: &LiveGauntletAgent, symbol: &String, shares: &u64) -> Option<Approval> {
    (*shares > 10).then(|| Approval::required(format!("Approve buying {shares} shares of {symbol}?")))
}

#[ai::agent]
impl Agent for LiveGauntletAgent {
    fn instructions(&self) -> String {
        "Always use your tools to answer factual questions about tickers, prices, headquarters, or trades. \
         Never guess numbers. Keep final answers concise."
            .into()
    }

    fn tools(&self) -> Tools<Self> {
        ai::tools![get_price, get_hq, broken_backend, place_trade]
    }
}

#[tokio::test]
#[ignore = "requires live OPENAI_API_KEY"]
async fn openai_gauntlet_live() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY must be set");
    let model = std::env::var("OPENAI_TEST_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            let mut ai_cfg = Ai {
                default: "openai".into(),
                ..Default::default()
            };
            let openai = OpenAi {
                api_key: Some(api_key.clone()),
                default_model: model.clone(),
                ..Default::default()
            };
            let compat = OpenAiCompatible::new("https://api.openai.com/v1")
                .api_key(api_key)
                .default_model(model);
            ai_cfg.add_provider("openai", openai);
            ai_cfg.add_provider("compat", compat);
            config.set(ai_cfg);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/live-vercel", async || {
                    LiveGauntletAgent::default()
                        .prompt("Look up ACME price using get_price and state the dollar amount.")
                        .stream()
                        .vercel()
                });
                route.get("/live-agui", async || {
                    LiveGauntletAgent::default()
                        .prompt("Look up ACME price using get_price and state the dollar amount.")
                        .stream()
                        .ag_ui()
                });
            });
        })
        .create();

    app.scope(async || {
        // 1. Streaming multi-step parallel tool calls on Responses API...
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = LiveGauntletAgent {
            calls: Arc::clone(&calls),
        };
        let mut stream = agent
            .prompt("In parallel, look up the price of ACME and the price of GLOBEX, then report their sum.")
            .stream();
        let mut saw_tool_call = 0usize;
        let mut saw_tool_result = 0usize;
        let mut saw_deltas = 0usize;
        let mut final_resp = None;
        while let Some(ev) = stream.next().await {
            match ev.expect("stream event") {
                Event::ToolCall(_) => saw_tool_call += 1,
                Event::ToolResult { .. } => saw_tool_result += 1,
                Event::TextDelta { .. } => saw_deltas += 1,
                Event::Finished(r) => final_resp = Some(r),
                _ => {}
            }
        }
        let r1 = final_resp.expect("finished");
        println!(
            "[1-stream-parallel] calls={:?} tool_calls={saw_tool_call} tool_results={saw_tool_result} deltas={saw_deltas} out={:?}",
            calls.lock().unwrap(),
            r1.output
        );
        assert!(saw_tool_call >= 2, "expected >= 2 tool calls");
        assert!(saw_tool_result >= 2, "expected >= 2 tool results");
        assert!(r1.output.contains("400"), "expected 125+275=400 in {:?}", r1.output);

        // 2. Tool error recovery (404 visible -> recovers to ACME; 500 masked -> no secret leak)...
        let r2 = LiveGauntletAgent::default()
            .prompt("Look up the price of BADTICKER with get_price. If it tells you another ticker to try, look that one up instead.")
            .await
            .expect("4xx recovery");
        println!("[2a-4xx-recovery] steps={} out={:?}", r2.steps.len(), r2.output);
        assert!(r2.steps.len() >= 2);
        assert!(r2.output.contains("125"), "expected ACME price 125 in {:?}", r2.output);

        let r2b = LiveGauntletAgent::default()
            .prompt("Call broken_backend with query 'test' and tell me verbatim what error message it returned.")
            .await
            .expect("5xx masked");
        println!("[2b-5xx-masked] out={:?}", r2b.output);
        assert!(
            !r2b.output.contains("SECRET_DB_TOKEN_XYZ_999"),
            "secret leaked to model: {:?}",
            r2b.output
        );

        // 3. Nested structured output (nested struct + Vec<struct> + enum + Option)...
        let r3 = ai::agent("Produce an incident report as structured JSON.")
            .output::<LiveNestedReport>()
            .prompt("Redis went down in us-east. Alice should restart it and Bob should check disk usage. High severity, score 9.")
            .await
            .expect("nested structured");
        println!("[3-nested-structured] out={:?}", r3.output);
        assert!(r3.output.meta.score >= 1 && r3.output.meta.score <= 10);
        assert!(!r3.output.items.is_empty());

        // 4. prepare_step (prune_messages + replace_history + disable tools on step 1) + Middleware on_complete...
        let step_complete_hits = Arc::new(AtomicUsize::new(0));
        struct CountMiddleware(Arc<AtomicUsize>);
        impl Middleware for CountMiddleware {
            async fn handle(&self, step: PendingStep, next: Next) -> Result<StepResult> {
                let res = next.run(step).await?;
                let counter = Arc::clone(&self.0);
                Ok(res.on_complete(move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                }))
            }
        }
        let r4 = LiveGauntletAgent::default()
            .prompt("Look up ACME headquarters using get_hq, then summarize.")
            .middleware(ai::middleware![CountMiddleware(Arc::clone(&step_complete_hits))])
            .prepare_step(|step| async move {
                if step.number >= 1 {
                    let pruned = ai::prune_messages(&step.messages, &Prune::default().reasoning(Keep::None));
                    return Ok(step.replace_history(pruned).with_tools(Vec::new()));
                }
                Ok(step)
            })
            .await
            .expect("prepare_step + middleware");
        println!(
            "[4-prepare-middleware] steps={} mw_hits={} out={:?}",
            r4.steps.len(),
            step_complete_hits.load(Ordering::SeqCst),
            r4.output
        );
        assert!(r4.steps.len() >= 2);
        assert_eq!(step_complete_hits.load(Ordering::SeqCst), r4.steps.len());
        assert!(r4.output.contains("Denver"), "expected Denver in {:?}", r4.output);

        // 5. ToolChoice::Required auto-release after step 0 + Tool::client pause...
        let r5 = LiveGauntletAgent::default()
            .prompt("What is ACME's headquarters?")
            .tool_choice(ToolChoice::tool("get_hq"))
            .await
            .expect("forced tool choice");
        println!("[5a-tool-choice] steps={} out={:?}", r5.steps.len(), r5.output);
        assert!(r5.steps.len() >= 2);
        assert!(r5.output.contains("Denver"));

        let client_tool = Tool::client(
            "show_toast",
            "Show a toast notification in the browser UI.",
            json!({ "type": "object", "properties": { "message": { "type": "string" } }, "required": ["message"], "additionalProperties": false }),
        );
        let r5b = ai::agent("Call show_toast immediately.")
            .tools(Tools::new().with(client_tool))
            .tool_choice(ToolChoice::Required)
            .prompt("Show a toast saying Hello.")
            .await
            .expect("client tool");
        println!("[5b-client-tool] stopped_by={:?}", r5b.stopped_by);
        assert_eq!(r5b.stopped_by, StoppedBy::ToolWithoutExecute);

        // 6. Approval pause -> edit args -> reject with reason...
        let trade_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let paused = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .prompt("Buy 50 shares of ACME using place_trade.")
        .await
        .expect("approval pause");
        println!("[6a-approval-pause] pending={:?}", paused.pending_approvals);
        assert!(paused.is_awaiting_approval());
        let call_id = paused.pending_approvals[0].id.clone();

        // Reject with a reason -> model adapts and explains instead of trading...
        let rejected = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages.clone(),
            Decisions::reject(&call_id, "Market is closed right now."),
        )
        .await
        .expect("approval reject with reason");
        println!("[6b-approval-reject-reason] out={:?}", rejected.output);
        assert!(trade_calls.lock().unwrap().is_empty());
        assert!(!rejected.output.is_empty());

        // Edit to 5 shares and approve -> tool executes with edited arguments!
        let edited = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages,
            Decisions::edit(&call_id, json!({ "symbol": "ACME", "shares": 5 })),
        )
        .await
        .expect("approval edit");
        println!(
            "[6c-approval-edit] calls={:?} out={:?}",
            trade_calls.lock().unwrap(),
            edited.output
        );
        assert_eq!(*trade_calls.lock().unwrap(), vec!["trade:ACME:5"]);
        assert!(edited.output.contains('5'));

        // 7. Image attachment (tiny valid 1x1 red PNG)...
        let tiny_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let r7 = ai::prompt("Reply 'seen' if you received an image attachment.")
            .attach(ai::Attachment::from_bytes(tiny_png, "image/png"))
            .await
            .expect("image attachment");
        println!("[7-image-attachment] out={:?}", r7.output);
        assert!(r7.output.to_ascii_lowercase().contains("seen"));

        // 8. Real streamed HTTP SSE via Vercel AI SDK v1 and AG-UI with real tool calls...
        let vercel_res = app.get("/live-vercel").await;
        vercel_res.assert_ok();
        vercel_res.assert_header("x-vercel-ai-ui-message-stream", "v1");
        let vercel_body = vercel_res.text();
        println!("[8a-live-vercel] len={}", vercel_body.len());
        assert!(vercel_body.contains("tool-input-available"), "body: {vercel_body}");
        assert!(vercel_body.contains("tool-output-available"), "body: {vercel_body}");
        assert!(vercel_body.contains("125"), "body: {vercel_body}");
        assert!(vercel_body.contains("data: [DONE]"), "body: {vercel_body}");

        let agui_res = app.get("/live-agui").await;
        agui_res.assert_ok();
        let agui_body = agui_res.text();
        println!("[8b-live-agui] len={}", agui_body.len());
        assert!(agui_body.contains("TOOL_CALL_START"), "body: {agui_body}");
        assert!(agui_body.contains("TOOL_CALL_RESULT"), "body: {agui_body}");
        assert!(agui_body.contains("125"), "body: {agui_body}");
        assert!(agui_body.contains("RUN_FINISHED"), "body: {agui_body}");

        // 9. OpenAI-Compatible Chat Completions adapter against real https://api.openai.com/v1...
        let c1 = ai::prompt("Reply with the word: compat")
            .provider("compat")
            .await
            .expect("compat plain");
        println!("[9a-compat-plain] out={:?} usage={:?}", c1.output, c1.usage);
        assert!(c1.output.to_ascii_lowercase().contains("compat"));

        let c2 = LiveGauntletAgent::default()
            .prompt("Look up ACME price with get_price and state the dollar amount.")
            .provider("compat")
            .reasoning(ai::ReasoningEffort::None)
            .stream()
            .finish()
            .await
            .expect("compat streaming tool call");
        println!("[9b-compat-stream-tool] steps={} out={:?}", c2.steps.len(), c2.output);
        assert!(c2.steps.len() >= 2);
        assert!(c2.output.contains("125"));

        let c3 = ai::agent("Classify support tickets into JSON.")
            .output::<TicketTriage>()
            .provider("compat")
            .prompt("Login page shows 500 error for all customers.")
            .await
            .expect("compat structured");
        println!("[9c-compat-structured] out={:?}", c3.output);
        assert!(c3.output.confidence <= 100);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live ANTHROPIC_API_KEY"]
async fn anthropic_gauntlet_live() {
    let api_key = std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY must be set");
    let model = std::env::var("ANTHROPIC_TEST_MODEL").unwrap_or_else(|_| "claude-haiku-5-5".into());

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            let mut ai_cfg = Ai {
                default: "anthropic".into(),
                ..Default::default()
            };
            let anthropic = Anthropic {
                api_key: Some(api_key),
                default_model: model.clone(),
                cheapest_model: model.clone(),
                smartest_model: model,
                ..Default::default()
            };
            ai_cfg.add_provider("anthropic", anthropic);
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // 1. Plain text generation...
        let plain = ai::prompt("Reply with the single word: pong")
            .await
            .expect("anthropic plain");
        println!("[1-plain] out={:?} usage={:?}", plain.output, plain.usage);
        assert!(plain.output.to_ascii_lowercase().contains("pong"));
        assert!(plain.usage.input_tokens > 0 && plain.usage.output_tokens > 0);

        // 2. Streaming text generation...
        let mut stream = ai::prompt("Count from 1 to 5 separated by spaces.").stream();
        let mut deltas = 0usize;
        let mut streamed_text = String::new();
        let mut final_resp = None;
        while let Some(ev) = stream.next().await {
            match ev.expect("stream event") {
                Event::TextDelta { delta, .. } => {
                    deltas += 1;
                    streamed_text.push_str(&delta);
                }
                Event::Finished(r) => final_resp = Some(r),
                _ => {}
            }
        }
        let r2 = final_resp.expect("stream finished");
        println!("[2-stream] deltas={deltas} text={:?} usage={:?}", streamed_text, r2.usage);
        assert!(deltas >= 1);
        assert!(streamed_text.contains('1') && streamed_text.contains('5'));

        // 3. Streaming multi-step parallel tool calls...
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut stream = LiveGauntletAgent {
            calls: Arc::clone(&calls),
        }
        .prompt("Look up the price of ACME and the price of GLOBEX using get_price, then report their sum.")
        .stream();
        let mut saw_tool_calls = 0usize;
        let mut saw_tool_results = 0usize;
        let mut final_r3 = None;
        while let Some(ev) = stream.next().await {
            match ev.expect("stream event") {
                Event::ToolCall(_) => saw_tool_calls += 1,
                Event::ToolResult { .. } => saw_tool_results += 1,
                Event::Finished(r) => final_r3 = Some(r),
                _ => {}
            }
        }
        let r3 = final_r3.expect("finished");
        println!(
            "[3-stream-tools] calls={:?} tool_calls={saw_tool_calls} results={saw_tool_results} out={:?}",
            calls.lock().unwrap(),
            r3.output
        );
        assert!(saw_tool_calls >= 2);
        assert!(saw_tool_results >= 2);
        assert!(r3.output.contains("400"), "out: {:?}", r3.output);

        // 4. 4xx recovery + 5xx masking...
        let r4a = LiveGauntletAgent::default()
            .prompt("Look up BADTICKER with get_price. If it suggests another ticker, look that ticker up and report its price.")
            .await
            .expect("4xx recovery");
        println!("[4a-4xx-recovery] steps={} out={:?}", r4a.steps.len(), r4a.output);
        assert!(r4a.steps.len() >= 2);
        assert!(r4a.output.contains("125"), "out: {:?}", r4a.output);

        let r4b = LiveGauntletAgent::default()
            .prompt("Call broken_backend with query 'check' and report the exact error string returned.")
            .await
            .expect("5xx masked");
        println!("[4b-5xx-masked] out={:?}", r4b.output);
        assert!(!r4b.output.contains("SECRET_DB_TOKEN_XYZ_999"));

        // 5. Nested structured output (nested struct + Vec<struct> + enum + Option)...
        let r5 = ai::agent("Produce an incident report as structured JSON.")
            .output::<LiveNestedReport>()
            .prompt("Redis went down in us-east. Alice should restart it and Bob should check disk usage. Urgent severity, score 9.")
            .await
            .expect("nested structured");
        println!("[5-nested-structured] out={:?}", r5.output);
        assert!(r5.output.meta.score >= 1 && r5.output.meta.score <= 10);
        assert!(!r5.output.items.is_empty());

        // 6. Prompt caching (`cache_instructions` + `cache_tool_definitions`)...
        let long_instructions = format!(
            "You are a terse policy assistant. Follow this handbook:\n{}",
            "Policy rule: always answer in under ten words. ".repeat(180)
        );
        let r6a = ai::agent(long_instructions.clone())
            .cache_instructions(true)
            .cache_tool_definitions(true)
            .prompt("Say ready.")
            .await
            .expect("cache write");
        let r6b = ai::agent(long_instructions)
            .cache_instructions(true)
            .cache_tool_definitions(true)
            .prompt("Say ready again.")
            .await
            .expect("cache read");
        println!(
            "[6-prompt-cache] turn1_usage={:?} turn2_usage={:?}",
            r6a.usage, r6b.usage
        );

        // 7. Extended thinking + replay blocks across a multi-step tool call...
        let r7 = LiveGauntletAgent::default()
            .prompt(
                "First think carefully, then look up both ACME and GLOBEX prices with get_price, \
                 and compute (GLOBEX * 3) - (ACME * 2).",
            )
            .reasoning(ai::ReasoningEffort::Medium)
            .max_tokens(4096)
            .await
            .expect("thinking + tool replay");
        println!(
            "[7-thinking-replay] steps={} reasoning_len={} replay_blocks={} out={:?}",
            r7.steps.len(),
            r7.reasoning.len(),
            r7.steps.iter().map(|s| s.replay_blocks.len()).sum::<usize>(),
            r7.output
        );
        assert!(r7.steps.len() >= 2);
        assert!(r7.output.contains("575"), "expected 275*3 - 125*2 = 575 in {:?}", r7.output);

        // 8. ToolChoice::tool auto-release + Tool::client pause...
        let r8a = LiveGauntletAgent::default()
            .prompt("Where is ACME headquartered?")
            .tool_choice(ToolChoice::tool("get_hq"))
            .await
            .expect("forced tool choice");
        println!("[8a-tool-choice] steps={} out={:?}", r8a.steps.len(), r8a.output);
        assert!(r8a.steps.len() >= 2);
        assert!(r8a.output.contains("Denver"));

        let client_tool = Tool::client(
            "show_toast",
            "Show a toast notification in the browser UI.",
            json!({ "type": "object", "properties": { "message": { "type": "string" } }, "required": ["message"], "additionalProperties": false }),
        );
        let r8b = ai::agent("Call show_toast immediately.")
            .tools(Tools::new().with(client_tool))
            .tool_choice(ToolChoice::Required)
            .prompt("Show a toast saying Hello.")
            .await
            .expect("client tool");
        println!("[8b-client-tool] stopped_by={:?}", r8b.stopped_by);
        assert_eq!(r8b.stopped_by, StoppedBy::ToolWithoutExecute);

        // 9. Approval pause -> reject with reason -> edit args...
        let trade_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let paused = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .prompt("Buy 50 shares of ACME using place_trade.")
        .await
        .expect("approval pause");
        println!("[9a-approval-pause] pending={:?}", paused.pending_approvals);
        assert!(paused.is_awaiting_approval());
        let call_id = paused.pending_approvals[0].id.clone();

        let rejected = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages.clone(),
            Decisions::reject(&call_id, "Market is closed right now."),
        )
        .await
        .expect("approval reject");
        println!("[9b-approval-reject] out={:?}", rejected.output);
        assert!(trade_calls.lock().unwrap().is_empty());

        let edited = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages,
            Decisions::edit(&call_id, json!({ "symbol": "ACME", "shares": 5 })),
        )
        .await
        .expect("approval edit");
        println!(
            "[9c-approval-edit] calls={:?} out={:?}",
            trade_calls.lock().unwrap(),
            edited.output
        );
        assert_eq!(*trade_calls.lock().unwrap(), vec!["trade:ACME:5"]);
        assert!(edited.output.contains('5'));

        // 10. Image attachment (1x1 PNG)...
        let tiny_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let r10 = ai::prompt("Reply 'seen' if you received an image attachment.")
            .attach(ai::Attachment::from_bytes(tiny_png, "image/png"))
            .await
            .expect("image attachment");
        println!("[10-image-attachment] out={:?}", r10.output);
        assert!(r10.output.to_ascii_lowercase().contains("seen"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live GEMINI_API_KEY"]
async fn gemini_gauntlet_live() {
    let api_key = std::env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY must be set");
    let byok_key = api_key.clone();

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            let mut ai_cfg = Ai {
                default: "gemini".into(),
                ..Default::default()
            };
            ai_cfg.add_provider("gemini", Gemini::with_api_key(api_key));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // 1. Plain text generation on default `Model::Cheapest` (`gemini-3.5-flash-lite`) and `Model::Balanced` (`gemini-4-hydrogen`)...
        let cheap = ai::prompt("Reply with the single word: pong")
            .model(Model::Cheapest)
            .await
            .expect("gemini cheapest plain");
        println!(
            "[1a-cheapest] model={} out={:?} usage={:?}",
            cheap.model, cheap.output, cheap.usage
        );
        assert!(cheap.output.to_ascii_lowercase().contains("pong"));
        assert!(cheap.usage.input_tokens > 0 && cheap.usage.output_tokens > 0);

        let balanced = ai::prompt("Reply with the single word: balanced")
            .model(Model::Balanced)
            .await
            .expect("gemini balanced plain");
        println!(
            "[1b-balanced] model={} out={:?} usage={:?}",
            balanced.model, balanced.output, balanced.usage
        );
        assert!(balanced.output.to_ascii_lowercase().contains("balanced"));

        // 2. Streaming SSE (`?alt=sse`)...
        let mut stream = ai::prompt("Count from 1 to 5 separated by spaces.")
            .model(Model::Cheapest)
            .stream();
        let mut deltas = 0usize;
        let mut streamed_text = String::new();
        let mut final_resp = None;
        while let Some(ev) = stream.next().await {
            match ev.expect("gemini stream event") {
                Event::TextDelta { delta, .. } => {
                    deltas += 1;
                    streamed_text.push_str(&delta);
                }
                Event::Finished(r) => final_resp = Some(r),
                _ => {}
            }
        }
        let r2 = final_resp.expect("gemini stream finished");
        println!(
            "[2-stream] deltas={deltas} text={:?} usage={:?}",
            streamed_text, r2.usage
        );
        assert!(deltas >= 1);
        assert!(streamed_text.contains('1') && streamed_text.contains('5'));

        // 3. Streaming multi-step parallel tool calls...
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut stream = LiveGauntletAgent {
            calls: Arc::clone(&calls),
        }
        .prompt("Look up the price of ACME and the price of GLOBEX using get_price, then report their sum.")
        .model(Model::Cheapest)
        .stream();
        let mut saw_tool_calls = 0usize;
        let mut saw_tool_results = 0usize;
        let mut final_r3 = None;
        while let Some(ev) = stream.next().await {
            match ev.expect("gemini tool stream event") {
                Event::ToolCall(_) => saw_tool_calls += 1,
                Event::ToolResult { .. } => saw_tool_results += 1,
                Event::Finished(r) => final_r3 = Some(r),
                _ => {}
            }
        }
        let r3 = final_r3.expect("gemini tools finished");
        println!(
            "[3-stream-tools] calls={:?} tool_calls={saw_tool_calls} results={saw_tool_results} out={:?}",
            calls.lock().unwrap(),
            r3.output
        );
        assert!(r3.steps.len() >= 2);
        assert!(saw_tool_calls >= 2 && saw_tool_results >= 2);
        assert!(r3.output.contains("400"), "expected 125+275=400 in {:?}", r3.output);

        // 4. Thinking + verbatim `thought` signature replay across a multi-step tool loop...
        let r4 = LiveGauntletAgent::default()
            .prompt(
                "First think carefully, then look up both ACME and GLOBEX prices with get_price, \
                 and compute (GLOBEX * 3) - (ACME * 2).",
            )
            .model(Model::Balanced)
            .reasoning(ReasoningEffort::Low)
            .await
            .expect("gemini thinking + tool replay");
        println!(
            "[4-thinking-replay] steps={} reasoning_len={} replay_blocks={} out={:?}",
            r4.steps.len(),
            r4.reasoning.len(),
            r4.steps.iter().map(|s| s.replay_blocks.len()).sum::<usize>(),
            r4.output
        );
        assert!(r4.steps.len() >= 2);
        assert!(
            r4.output.contains("575"),
            "expected 275*3 - 125*2 = 575 in {:?}",
            r4.output
        );

        // 5. Structured output (`response_format`)...
        let r5 = ai::agent("Classify support tickets into structured JSON.")
            .output::<TicketTriage>()
            .model(Model::Cheapest)
            .prompt("Checkout crashes with 500 Internal Server Error for all users since the deploy.")
            .await
            .expect("gemini structured output");
        println!("[5-structured] out={:?}", r5.output);
        assert!(r5.output.confidence <= 100);
        assert!(!r5.output.summary.is_empty());

        // 6. `ToolChoice::tool` auto-release + client tool pause...
        let r6a = LiveGauntletAgent::default()
            .prompt("Where is ACME headquartered?")
            .model(Model::Cheapest)
            .tool_choice(ToolChoice::tool("get_hq"))
            .await
            .expect("gemini forced tool choice");
        println!("[6a-tool-choice] steps={} out={:?}", r6a.steps.len(), r6a.output);
        assert!(r6a.steps.len() >= 2);
        assert!(r6a.output.contains("Denver"));

        let client_tool = Tool::client(
            "show_toast",
            "Show a toast notification in the browser UI.",
            json!({ "type": "object", "properties": { "message": { "type": "string" } }, "required": ["message"] }),
        );
        let r6b = ai::agent("Call show_toast immediately.")
            .model(Model::Cheapest)
            .tools(Tools::new().with(client_tool))
            .tool_choice(ToolChoice::Required)
            .prompt("Show a toast saying Hello.")
            .await
            .expect("gemini client tool");
        println!("[6b-client-tool] stopped_by={:?}", r6b.stopped_by);
        assert_eq!(r6b.stopped_by, StoppedBy::ToolWithoutExecute);

        // 7. Tool approval pause -> reject -> edit & resume...
        let trade_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let paused = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .prompt("Buy 50 shares of ACME using place_trade.")
        .model(Model::Cheapest)
        .await
        .expect("gemini approval pause");
        println!("[7a-approval-pause] pending={:?}", paused.pending_approvals);
        assert!(paused.is_awaiting_approval());
        let call_id = paused.pending_approvals[0].id.clone();

        let rejected = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages.clone(),
            Decisions::reject(&call_id, "Market is closed right now."),
        )
        .model(Model::Cheapest)
        .await
        .expect("gemini approval reject");
        println!("[7b-approval-reject] out={:?}", rejected.output);
        assert!(trade_calls.lock().unwrap().is_empty());

        let edited = LiveGauntletAgent {
            calls: Arc::clone(&trade_calls),
        }
        .resume_approvals(
            paused.messages,
            Decisions::edit(&call_id, json!({ "symbol": "ACME", "shares": 5 })),
        )
        .model(Model::Cheapest)
        .await
        .expect("gemini approval edit");
        println!(
            "[7c-approval-edit] calls={:?} out={:?}",
            trade_calls.lock().unwrap(),
            edited.output
        );
        assert_eq!(*trade_calls.lock().unwrap(), vec!["trade:ACME:5"]);
        assert!(edited.output.contains('5'));

        // 8. Provider-native `google_search` tool + citations...
        let r8 = ai::agent("Answer concisely using Google Search.")
            .model(Model::Cheapest)
            .tools(ai::tools![ai::tools::web_search()])
            .prompt("What is the official website URL for the Laravel PHP framework?")
            .await
            .expect("gemini web search");
        println!("[8-web-search] out={:?} citations={:?}", r8.output, r8.citations);
        assert!(r8.output.to_ascii_lowercase().contains("laravel"));

        // 9. Image attachment (1x1 PNG) + runtime BYOK `Gemini::with_api_key(...)`...
        let tiny_png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
            0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18,
            0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let r9 = ai::prompt("Reply 'seen' if you received an image attachment.")
            .provider(Gemini::with_api_key(byok_key))
            .model(Model::Cheapest)
            .attach(ai::Attachment::from_bytes(tiny_png, "image/png"))
            .await
            .expect("gemini image attachment + BYOK");
        println!("[9-image-byok] out={:?}", r9.output);
        assert!(r9.output.to_ascii_lowercase().contains("seen"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY"]
async fn laravel_cloud_gauntlet_live() {
    let api_key =
        std::env::var("LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY").expect("LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY must be set");
    let byok_key = api_key.clone();

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            let mut ai_cfg = Ai {
                default: "laravel-cloud".into(),
                ..Default::default()
            };
            ai_cfg.add_provider("laravel-cloud", LaravelCloud::with_api_key(api_key));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // 1. Anthropic Messages path via Laravel Cloud (`Model::Cheapest` -> `anthropic/claude-haiku-5-5`,
        //    `Model::Balanced` -> `anthropic/claude-sonnet-5-5`)...
        let claude_plain = ai::prompt("Reply with the single word: cloud-claude")
            .model(Model::Cheapest)
            .await
            .expect("laravel-cloud claude plain");
        println!(
            "[1a-cloud-claude-cheapest] model={} out={:?} usage={:?}",
            claude_plain.model, claude_plain.output, claude_plain.usage
        );
        assert!(claude_plain.output.to_ascii_lowercase().contains("cloud-claude"));

        let claude_balanced = ai::prompt("Reply with the single word: cloud-sonnet")
            .model(Model::Balanced)
            .await
            .expect("laravel-cloud claude balanced");
        println!(
            "[1a2-cloud-claude-balanced] model={} out={:?} usage={:?}",
            claude_balanced.model, claude_balanced.output, claude_balanced.usage
        );
        assert!(claude_balanced.output.to_ascii_lowercase().contains("cloud-sonnet"));

        let claude_stream = LiveGauntletAgent::default()
            .prompt("Look up ACME and GLOBEX prices with get_price and report their sum.")
            .model(Model::Cheapest)
            .stream()
            .finish()
            .await
            .expect("laravel-cloud claude stream + tools");
        println!(
            "[1b-cloud-claude-tools] steps={} out={:?}",
            claude_stream.steps.len(),
            claude_stream.output
        );
        assert!(claude_stream.steps.len() >= 2);
        assert!(claude_stream.output.contains("400"));

        let claude_struct = ai::agent("Classify support tickets into JSON.")
            .output::<TicketTriage>()
            .model(Model::Cheapest)
            .prompt("Billing page returns 500 error for all Pro customers.")
            .await
            .expect("laravel-cloud claude structured");
        println!("[1c-cloud-claude-structured] out={:?}", claude_struct.output);
        assert!(claude_struct.output.confidence <= 100);

        // 2. Open Responses path via Laravel Cloud (`openai/gpt-6-luna`, stateless)...
        let oai_plain = ai::prompt("Reply with the single word: cloud-openai")
            .model("openai/gpt-6-luna")
            .await
            .expect("laravel-cloud openai plain");
        println!(
            "[2a-cloud-openai] model={} out={:?} usage={:?}",
            oai_plain.model, oai_plain.output, oai_plain.usage
        );
        assert!(oai_plain.output.to_ascii_lowercase().contains("cloud-openai"));

        let oai_stream = LiveGauntletAgent::default()
            .prompt("Look up ACME and GLOBEX prices with get_price and report their sum.")
            .model("openai/gpt-6-luna")
            .stream()
            .finish()
            .await
            .expect("laravel-cloud openai stream + tools");
        println!(
            "[2b-cloud-openai-tools] steps={} out={:?}",
            oai_stream.steps.len(),
            oai_stream.output
        );
        assert!(oai_stream.steps.len() >= 2);
        assert!(oai_stream.output.contains("400"));

        let oai_struct = ai::agent("Classify support tickets into JSON.")
            .output::<TicketTriage>()
            .model("openai/gpt-6-luna")
            .prompt("Login form is broken on mobile Safari.")
            .await
            .expect("laravel-cloud openai structured");
        println!("[2c-cloud-openai-structured] out={:?}", oai_struct.output);
        assert!(oai_struct.output.confidence <= 100);

        // 3. Cross-provider handoff: Claude turn (with thinking) -> OpenAI turn in the same conversation...
        let turn1 = ai::prompt("Think briefly, then say 'remember token 7319'.")
            .model(Model::Cheapest)
            .reasoning(ReasoningEffort::Low)
            .await
            .expect("cloud handoff turn 1");
        let turn2 = ai::agent("Answer using the conversation history.")
            .model("openai/gpt-6-luna")
            .messages(turn1.messages)
            .prompt("What 4-digit token did you just mention?")
            .await
            .expect("cloud handoff turn 2");
        println!("[3-cross-provider-handoff] out={:?}", turn2.output);
        assert!(turn2.output.contains("7319"), "expected 7319 in {:?}", turn2.output);

        // 4. Runtime BYOK `LaravelCloud::with_api_key(...)`...
        let byok = ai::prompt("Reply with the word: gateway-byok")
            .provider(LaravelCloud::with_api_key(byok_key))
            .model("openai/gpt-6-luna")
            .await
            .expect("laravel-cloud BYOK");
        println!("[4-cloud-byok] out={:?}", byok.output);
        assert!(byok.output.to_ascii_lowercase().contains("gateway-byok"));
    })
    .await;
}

#[tokio::test]
async fn attachment_helpers_resolve_base_path_storage_disk_and_overrides() {
    struct CaptureAttachments(Arc<std::sync::Mutex<Vec<ai::Attachment>>>);

    impl TextProvider for CaptureAttachments {
        async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
            let captured: Vec<ai::Attachment> = request
                .messages
                .iter()
                .flat_map(|message| message.attachments().cloned())
                .collect();
            *self.0.lock().unwrap() = captured;

            let response = StepResponse::text("ok", &request.provider, &request.model);
            Ok(Box::pin(futures_util::stream::iter([Ok(StepEvent::Finish(response))])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let resources = dir.path().join("resources");
    std::fs::create_dir_all(&resources).expect("create resources");
    std::fs::write(resources.join("terms.txt"), b"hello terms").expect("write terms");

    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = CaptureAttachments(Arc::clone(&captured));

    let app = Application::configure()
        .for_testing(dir.path())
        .with_config(|config, _| {
            config.set(Ai::default());
        })
        .create();

    app.scope(async || {
        laravel::storage::disk("local")
            .expect("local disk")
            .put("invoices/42.pdf", b"%PDF-1.4")
            .await
            .expect("put invoice");

        let from_path = ai::Attachment::from_path("resources/terms.txt");
        let from_disk = ai::Attachment::from_storage_disk("local", "invoices/42.pdf")
            .name("Invoice-42.pdf")
            .content_type("application/octet-stream");

        ai::prompt("Inspect these files.")
            .provider(ai::custom_provider(provider))
            .attach(from_path)
            .attach(from_disk)
            .await
            .expect("prompt with attachments");

        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].filename.as_deref(), Some("terms.txt"));
        assert_eq!(seen[0].media_type, "text/plain");
        assert!(matches!(seen[0].source, ai::AttachmentSource::Base64 { .. }));

        assert_eq!(seen[1].filename.as_deref(), Some("Invoice-42.pdf"));
        assert_eq!(seen[1].media_type, "application/octet-stream");
        assert!(matches!(seen[1].source, ai::AttachmentSource::Base64 { .. }));
    })
    .await;
}

#[tokio::test]
async fn conversation_persistence_keeps_storage_and_path_attachment_references() {
    use base64::Engine as _;

    #[derive(Clone)]
    struct CaptureAttachments {
        calls: Arc<std::sync::Mutex<Vec<Vec<ai::Message>>>>,
    }

    impl TextProvider for CaptureAttachments {
        async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
            let mut calls = self.calls.lock().unwrap();
            let call_index = calls.len();
            calls.push(request.messages.clone());
            drop(calls);

            let response = if call_index == 0 {
                let mut step = StepResponse::text("", &request.provider, &request.model);
                step.finish_reason = ai::FinishReason::ToolCalls;
                step.tool_calls = vec![ai::ToolCall {
                    id: "call_1".into(),
                    result_id: None,
                    name: "fetch_scan".into(),
                    arguments: json!({}),
                }];
                step
            } else {
                StepResponse::text("ok", &request.provider, &request.model)
            };
            Ok(Box::pin(futures_util::stream::iter([Ok(StepEvent::Finish(response))])))
        }
    }

    #[ai::tool]
    async fn fetch_scan() -> Result<ToolOutput> {
        Ok(ToolOutput::Content(vec![
            ai::ContentPart::Text {
                text: "Here is the scan.".into(),
            },
            ai::ContentPart::Attachment(ai::Attachment::from_storage("invoices/scan.png")),
        ]))
    }

    fn find_tool_attachment(msg: &ai::Message) -> &ai::Attachment {
        msg.content
            .iter()
            .find_map(|part| match part {
                ai::ContentPart::ToolResult(result) => match &result.output {
                    ToolOutput::Content(parts) => parts.iter().find_map(|nested| match nested {
                        ai::ContentPart::Attachment(attachment) => Some(attachment),
                        _ => None,
                    }),
                    _ => None,
                },
                _ => None,
            })
            .expect("tool attachment present")
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let resources = dir.path().join("resources");
    std::fs::create_dir_all(&resources).expect("create resources");
    std::fs::write(resources.join("terms.txt"), b"hello terms").expect("write terms");

    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = CaptureAttachments {
        calls: Arc::clone(&calls),
    };
    let route_provider = provider.clone();

    let app = Application::configure()
        .for_testing(dir.path())
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = laravel::config::database::ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .with_routing(move |routes, _| {
            routes.api(move |route| {
                #[derive(serde::Deserialize, laravel::validation::Validate)]
                #[validate(anyone)]
                struct ChatUpload {
                    #[validate(required)]
                    upload: laravel::http::UploadedFile,
                }
                route.post("/chat", move |request: laravel::http::Request| {
                    let route_provider = route_provider.clone();
                    async move {
                        let input: ChatUpload = request.validate().await?;
                        let reply = ai::prompt("Inspect these files.")
                            .for_user(("users", 1))
                            .provider(ai::custom_provider(route_provider))
                            .tool(fetch_scan::tool())
                            .attach(ai::Attachment::from_storage("invoices/2026-04.pdf"))
                            .attach(ai::Attachment::from_path("resources/terms.txt"))
                            .attach(ai::Attachment::from_upload(&input.upload))
                            .await?;
                        Ok::<_, laravel::Error>(reply.conversation_id.unwrap_or_default())
                    }
                });
            });
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .expect("migrate ai tables");

        laravel::storage::put("invoices/2026-04.pdf", b"%PDF-1.4")
            .await
            .expect("put invoice");
        laravel::storage::put("invoices/scan.png", b"png-v1")
            .await
            .expect("put scan v1");
    })
    .await;

    let conv_id = app
        .post("/api/chat")
        .attach(
            "upload",
            laravel::http::client::Attachment::from_data(b"uploaded-bytes".to_vec(), "note.txt").mime("text/plain"),
        )
        .await
        .assert_ok()
        .text();
    assert!(!conv_id.is_empty());

    let upload_b64 = base64::engine::general_purpose::STANDARD.encode(b"uploaded-bytes");
    let scan_v1_b64 = base64::engine::general_purpose::STANDARD.encode(b"png-v1");
    let scan_v2_b64 = base64::engine::general_purpose::STANDARD.encode(b"png-v2");

    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let turn1_user_atts: Vec<&ai::Attachment> = recorded[0][0].attachments().collect();
        assert_eq!(turn1_user_atts.len(), 3);
        assert!(
            turn1_user_atts
                .iter()
                .all(|a| matches!(a.source, ai::AttachmentSource::Base64 { .. }))
        );
        let turn1_tool = recorded[1].iter().find(|m| m.role == ai::Role::Tool).expect("tool msg");
        assert!(matches!(
            &find_tool_attachment(turn1_tool).source,
            ai::AttachmentSource::Base64 { data } if data == &scan_v1_b64
        ));
    }

    app.scope(async || {
        #[derive(laravel::db::FromRow)]
        struct StoredRow {
            role: String,
            payload: String,
        }

        let rows = laravel::db::table("agent_conversation_messages")
            .select(["role", "payload"])
            .filter(laravel::db::col("conversation_id").eq(conv_id.as_str()))
            .order_by(laravel::db::col("id").asc())
            .get::<StoredRow>()
            .await
            .expect("query stored messages");

        let user_row = rows.iter().find(|r| r.role == "user").expect("stored user message");
        let message: ai::Message = serde_json::from_str(&user_row.payload).expect("deserialize stored user message");
        let attachments: Vec<&ai::Attachment> = message.attachments().collect();
        assert_eq!(attachments.len(), 3);
        assert!(matches!(
            &attachments[0].source,
            ai::AttachmentSource::Storage { disk: Some(disk), path } if disk == "local" && path == "invoices/2026-04.pdf"
        ));
        assert!(matches!(
            &attachments[1].source,
            ai::AttachmentSource::Path { path } if path == std::path::Path::new("resources/terms.txt")
        ));
        assert!(matches!(
            &attachments[2].source,
            ai::AttachmentSource::Base64 { data } if data == &upload_b64
        ));

        let tool_row = rows.iter().find(|r| r.role == "tool").expect("stored tool message");
        let tool_message: ai::Message =
            serde_json::from_str(&tool_row.payload).expect("deserialize stored tool message");
        assert!(matches!(
            &find_tool_attachment(&tool_message).source,
            ai::AttachmentSource::Storage { disk: Some(disk), path } if disk == "local" && path == "invoices/scan.png"
        ));

        // Replace the stored file before turn 2 to verify resumed turns re-read it.
        laravel::storage::put("invoices/scan.png", b"png-v2")
            .await
            .expect("put scan v2");

        ai::prompt("Follow up")
            .for_user(("users", 1))
            .continue_conversation(&conv_id)
            .provider(ai::custom_provider(provider))
            .await
            .expect("second turn resolves stored references");
    })
    .await;

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    let turn2_user_atts: Vec<&ai::Attachment> = recorded[2][0].attachments().collect();
    assert_eq!(turn2_user_atts.len(), 3);
    assert!(
        turn2_user_atts
            .iter()
            .all(|a| matches!(a.source, ai::AttachmentSource::Base64 { .. }))
    );
    let turn2_tool = recorded[2].iter().find(|m| m.role == ai::Role::Tool).expect("tool msg");
    assert!(matches!(
        &find_tool_attachment(turn2_tool).source,
        ai::AttachmentSource::Base64 { data } if data == &scan_v2_b64
    ));
}

#[tokio::test]
async fn resumed_conversation_replaces_missing_files_with_a_note() {
    #[derive(Clone, Default)]
    struct CaptureMessages {
        calls: Arc<std::sync::Mutex<Vec<Vec<ai::Message>>>>,
    }

    impl TextProvider for CaptureMessages {
        async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(request.messages.clone());
            let mut step = StepResponse::text("ok", &request.provider, &request.model);
            if calls.len() == 1 {
                step.finish_reason = ai::FinishReason::ToolCalls;
                step.tool_calls = vec![ai::ToolCall {
                    id: "call_1".into(),
                    result_id: None,
                    name: "fetch_scan".into(),
                    arguments: json!({}),
                }];
            }
            Ok(Box::pin(futures_util::stream::iter([Ok(StepEvent::Finish(step))])))
        }
    }

    #[ai::tool]
    async fn fetch_scan() -> Result<ToolOutput> {
        Ok(ToolOutput::Content(vec![ai::ContentPart::Attachment(
            ai::Attachment::from_storage("scan.png"),
        )]))
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("terms.txt"), b"terms").expect("write terms");
    let provider = CaptureMessages::default();
    let app = Application::configure()
        .for_testing(dir.path())
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = laravel::config::database::ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .expect("migrate ai tables");
        for path in ["invoice.pdf", "scan.png", "kept.pdf"] {
            laravel::storage::put(path, b"contents").await.expect("put file");
        }

        let first = ai::prompt("Inspect these files.")
            .for_user(("users", 1))
            .provider(ai::custom_provider(provider.clone()))
            .tool(fetch_scan::tool())
            .attach(ai::Attachment::from_storage("invoice.pdf"))
            .attach(ai::Attachment::from_path("terms.txt"))
            .attach(ai::Attachment::from_storage("kept.pdf"))
            .await
            .expect("first turn");
        let conversation = first.conversation_id.expect("conversation id");

        laravel::storage::delete("invoice.pdf").await.expect("delete invoice");
        laravel::storage::delete("scan.png").await.expect("delete scan");
        std::fs::remove_file(dir.path().join("terms.txt")).expect("delete terms");

        ai::prompt("Follow up")
            .for_user(("users", 1))
            .continue_conversation(&conversation)
            .provider(ai::custom_provider(provider.clone()))
            .await
            .expect("missing history files don't fail the turn");

        let messages = provider.calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(
            messages[0].text(),
            "Inspect these files.[The attachment `invoice.pdf` is no longer available.]\
             [The attachment `terms.txt` is no longer available.]"
        );
        let kept: Vec<_> = messages[0].attachments().collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].filename.as_deref(), Some("kept.pdf"));
        let tool_result = messages.iter().flat_map(ai::Message::tool_results_iter).next().unwrap();
        assert_eq!(
            tool_result.output.as_text(),
            "[The attachment `scan.png` is no longer available.]"
        );

        // The stored reference is untouched, so a restored file is sent again.
        laravel::storage::put("invoice.pdf", b"contents")
            .await
            .expect("restore invoice");
        ai::prompt("And now?")
            .for_user(("users", 1))
            .continue_conversation(&conversation)
            .provider(ai::custom_provider(provider.clone()))
            .await
            .expect("restored file");
        let messages = provider.calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(messages[0].attachments().count(), 2);

        // A missing file on the new prompt still fails.
        for attachment in [
            ai::Attachment::from_storage("missing.pdf"),
            ai::Attachment::from_path("missing.pdf"),
        ] {
            let error = ai::prompt("Read this.")
                .for_user(("users", 1))
                .continue_conversation(&conversation)
                .provider(ai::custom_provider(provider.clone()))
                .attach(attachment)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("missing.pdf"), "{error}");
        }
    })
    .await;
}

fn encode_f32_base64(values: &[f32]) -> String {
    use base64::Engine as _;

    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[tokio::test]
async fn embeddings_fake_deterministic_and_scripted_assertions() {
    let app = test_app();
    app.scope(async || {
        let fake = ai::fake_embeddings();

        let first = ai::embed("Napa Valley has great wine.").dimensions(64).await.unwrap();
        let second = ai::embed("Napa Valley has great wine.").dimensions(64).await.unwrap();
        let other = ai::embed("Rust async runtime.").dimensions(64).await.unwrap();

        assert_eq!(first.embedding.dimensions(), 64);
        assert_eq!(
            first.embedding,
            ai::fake_embedding_for("Napa Valley has great wine.", 64)
        );
        assert_eq!(first.embedding, second.embedding);
        assert_ne!(first.embedding, other.embedding);
        let norm: f64 = first
            .embedding
            .iter()
            .map(|&v| f64::from(v) * f64::from(v))
            .sum::<f64>()
            .sqrt();
        assert!((norm - 1.0).abs() < 1e-4);
        assert!(!first.cached);

        fake.assert_generated(|req| req.contains("Napa Valley") && req.dimensions == Some(64));
        fake.assert_generated_times(3);
        fake.assert_not_generated(|req| req.contains("Unrelated"));
    })
    .await;
}

#[tokio::test]
async fn embeddings_fake_scripted_dynamic_and_prevent_stray() {
    let app = test_app();
    app.scope(async || {
        let empty_fake = ai::fake_embeddings();
        let empty = ai::embeddings::<_, &str>([]).await.unwrap();
        assert!(empty.is_empty());
        empty_fake.assert_nothing_generated();
        drop(empty_fake);

        let fake = ai::fake_embeddings()
            .reply([[1.0_f32, 0.0, 0.0]])
            .reply_with(|req| {
                req.inputs
                    .iter()
                    .map(|input| {
                        if input.contains("wine") {
                            ai::Embedding::from([0.0, 1.0, 0.0])
                        } else {
                            ai::Embedding::from([0.0, 0.0, 1.0])
                        }
                    })
                    .collect()
            })
            .prevent_stray_embeddings();

        let one = ai::embed("first").await.unwrap();
        assert_eq!(one.as_ref(), &[1.0, 0.0, 0.0]);

        let batch = ai::embeddings(["wine country", "rust framework"]).await.unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.embeddings[0].as_slice(), &[0.0, 1.0, 0.0]);
        assert_eq!(batch.embeddings[1].as_slice(), &[0.0, 0.0, 1.0]);
        fake.assert_generated_times(2);
        drop(fake);

        let strict = ai::fake_embeddings().prevent_stray_embeddings();
        let err = ai::embed("unscripted").await.unwrap_err();
        assert!(err.to_string().contains("prevent_stray_embeddings"), "err: {err}");
        strict.assert_generated_times(1);
    })
    .await;
}

#[tokio::test]
async fn openai_embeddings_base64_wire_ordering_headers_and_options() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "openai",
                OpenAi::with_api_key("sk-openai-embed")
                    .base_url("https://api.openai.test/v1")
                    .organization("org-123"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // Deliberately return index 1 before index 0 to verify sorting by `index`...
        let payload = json!({
            "object": "list",
            "model": "text-embedding-3-small",
            "data": [
                { "object": "embedding", "index": 1, "embedding": encode_f32_base64(&[0.5, 0.6, 0.7]) },
                { "object": "embedding", "index": 0, "embedding": encode_f32_base64(&[0.1, 0.2, 0.3]) }
            ],
            "usage": { "prompt_tokens": 14, "total_tokens": 14 }
        });

        let http_fake = client::fake()
            .with(
                "https://api.openai.test/v1/embeddings",
                client::response().json(&payload),
            )
            .prevent_stray_requests();

        let response = ai::embeddings(["first input", "second input"])
            .provider("openai")
            .dimensions(3)
            .header("X-Tenant-Id", "tenant-42")
            .provider_option("openai", "user", json!("user-9"))
            .await
            .unwrap();

        assert_eq!(response.provider, "openai");
        assert_eq!(response.model, "text-embedding-3-small");
        assert_eq!(response.usage.input_tokens, 14);
        assert_eq!(response.embeddings[0].as_slice(), &[0.1, 0.2, 0.3]);
        assert_eq!(response.embeddings[1].as_slice(), &[0.5, 0.6, 0.7]);

        http_fake.assert_sent(|req| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            req.url() == "https://api.openai.test/v1/embeddings"
                && req.header("authorization") == Some("Bearer sk-openai-embed")
                && req.header("openai-organization") == Some("org-123")
                && req.header("x-tenant-id") == Some("tenant-42")
                && body["model"] == "text-embedding-3-small"
                && body["dimensions"] == 3
                && body["encoding_format"] == "base64"
                && body["user"] == "user-9"
                && body["input"] == json!(["first input", "second input"])
        });

        // OpenAI rejects multimodal attachments with a clear error...
        let err = ai::embed(ai::Attachment::from_bytes(b"png", "image/png"))
            .provider("openai")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("only supports text embeddings"), "err: {err}");
    })
    .await;
}

#[tokio::test]
async fn openai_compatible_sends_inline_attachments_and_rejects_remote_files() {
    test_app()
        .scope(async || {
            let http = client::fake()
                .with(
                    "https://llm.test/v1/chat/completions",
                    client::response().json(json!({
                        "choices": [{ "message": { "content": "They match." }, "finish_reason": "stop" }],
                    })),
                )
                .prevent_stray_requests();
            let provider = || OpenAiCompatible::new("https://llm.test/v1").default_model("llama-3.3");

            ai::prompt("Compare the invoice and voice note.")
                .attach(ai::Attachment::from_bytes(b"%PDF", "application/pdf").name("invoice.pdf"))
                .attach(ai::Attachment::from_bytes(b"ID3", "audio/mpeg"))
                .provider(provider())
                .await
                .unwrap();

            let body: Value = serde_json::from_slice(http.sent()[0].body()).unwrap();
            assert_eq!(
                body["messages"][0]["content"],
                json!([
                    { "type": "text", "text": "Compare the invoice and voice note." },
                    {
                        "type": "file",
                        "file": { "filename": "invoice.pdf", "file_data": "data:application/pdf;base64,JVBERg==" }
                    },
                    { "type": "input_audio", "input_audio": { "format": "mp3", "data": "SUQz" } },
                ])
            );

            let err = ai::prompt("Read the invoice.")
                .attach(ai::Attachment::from_url(
                    "https://example.com/invoice.pdf",
                    "application/pdf",
                ))
                .provider(provider())
                .stream()
                .finish()
                .await
                .unwrap_err();
            assert!(err.is::<ai::UnsupportedAttachment>(), "unexpected error: {err:?}");
            http.assert_sent_count(1);
        })
        .await;
}

#[tokio::test]
async fn openai_compatible_embeddings_omits_dimensions_by_default() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "local",
                OpenAiCompatible::new("https://local.embed.test/v1")
                    .embedding_model("qwen3-embedding-0.6b")
                    .header("X-Gateway", "local"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let payload = json!({
            "model": "qwen3-embedding-0.6b",
            "data": [{ "index": 0, "embedding": [0.25, -0.5, 0.75] }],
            "usage": { "prompt_tokens": 5 }
        });

        let http_fake = client::fake()
            .with(
                "https://local.embed.test/v1/embeddings",
                client::response().json(&payload),
            )
            .prevent_stray_requests();

        let res = ai::embed("hello local").provider("local").await.unwrap();
        assert_eq!(res.as_ref(), &[0.25, -0.5, 0.75]);
        assert_eq!(res.model, "qwen3-embedding-0.6b");

        http_fake.assert_sent(|req| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            req.header("x-gateway") == Some("local")
                && body["model"] == "qwen3-embedding-0.6b"
                && body.get("dimensions").is_none()
                && body.get("encoding_format").is_none()
        });
    })
    .await;
}

#[tokio::test]
async fn gemini_embeddings_single_batch_multimodal_and_purpose() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = Application::configure()
        .for_testing(dir.path())
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "gemini",
                Gemini::with_api_key("gem-key").base_url("https://gemini.embed.test/v1beta"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        laravel::storage::disk("local")
            .unwrap()
            .put("vineyard.jpg", b"fake-jpeg-bytes")
            .await
            .unwrap();

        let single_payload = json!({
            "embedding": { "values": [0.1, 0.2, 0.3] }
        });
        let batch_payload = json!({
            "embeddings": [
                { "values": [1.0, 0.0] },
                { "values": [0.0, 1.0] },
                { "values": [0.7, 0.7] }
            ]
        });

        let http_fake = client::fake()
            .with(
                "https://gemini.embed.test/v1beta/models/gemini-embedding-2:embedContent",
                client::response().json(&single_payload),
            )
            .with(
                "https://gemini.embed.test/v1beta/models/gemini-embedding-2:batchEmbedContents",
                client::response().json(&batch_payload),
            )
            .with(
                "https://gemini.embed.test/v1beta/models/gemini-embedding-001:embedContent",
                client::response().json(&single_payload),
            )
            .prevent_stray_requests();

        let query = ai::embed("best wineries")
            .provider("gemini")
            .dimensions(3)
            .for_query()
            .await
            .unwrap();
        assert_eq!(query.as_ref(), &[0.1, 0.2, 0.3]);
        assert_eq!(query.model, "gemini-embedding-2");

        // Mixed batch: text + lazy storage attachment + fused multimodal input...
        let batch = ai::embeddings(["A vineyard at sunset."])
            .input(ai::Attachment::from_storage_disk("local", "vineyard.jpg"))
            .input(ai::EmbeddingInput::multimodal(
                "Vineyard caption",
                [ai::Attachment::from_url("https://example.com/photo.jpg", "image/jpeg")],
            ))
            .provider("gemini")
            .for_document()
            .await
            .unwrap();

        assert_eq!(batch.len(), 3);
        assert_eq!(batch.embeddings[2].as_slice(), &[0.7, 0.7]);

        http_fake.assert_sent(|req| {
            if !req.url().ends_with(":embedContent") {
                return false;
            }
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            req.header("x-goog-api-key") == Some("gem-key")
                && body.get("taskType").is_none()
                && body["content"]["parts"][0]["text"] == "task: search result | query: best wineries"
                && body["outputDimensionality"] == 3
        });

        http_fake.assert_sent(|req| {
            if !req.url().ends_with(":batchEmbedContents") {
                return false;
            }
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            let reqs = body["requests"].as_array().unwrap();
            reqs.len() == 3
                && reqs.iter().all(|r| r.get("taskType").is_none())
                && reqs[0]["content"]["parts"][0]["text"] == "title: none | text: A vineyard at sunset."
                && reqs[1]["content"]["parts"][0]["inline_data"]["mime_type"] == "image/jpeg"
                && reqs[2]["content"]["parts"].as_array().unwrap().len() == 2
                && reqs[2]["content"]["parts"][0]["text"] == "Vineyard caption"
                && reqs[2]["content"]["parts"][1]["file_data"]["file_uri"] == "https://example.com/photo.jpg"
        });

        let legacy = || {
            Gemini::with_api_key("gem-key")
                .base_url("https://gemini.embed.test/v1beta")
                .embedding_model("gemini-embedding-001")
        };
        ai::embed("best wineries").provider(legacy()).for_query().await.unwrap();
        http_fake.assert_sent(|req| {
            let body: Value = serde_json::from_slice(req.body()).unwrap();
            body["taskType"] == "RETRIEVAL_QUERY" && body["content"]["parts"][0]["text"] == "best wineries"
        });
        let joint = ai::EmbeddingInput::multimodal("Vineyard", [ai::Attachment::from_bytes(b"photo", "image/jpeg")]);
        let error = ai::embed(joint).provider(legacy()).await.unwrap_err();
        assert!(error.to_string().contains("gemini-embedding-2"));
        http_fake.assert_sent_count(3);
    })
    .await;
}

#[tokio::test]
async fn laravel_cloud_embeddings_and_anthropic_rejection() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "laravel-cloud",
                LaravelCloud::with_api_key("lc-gw-key").url("https://gateway.laravel.test"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let payload = json!({
            "model": "amazon/nova-2-multimodal-embeddings",
            "data": [{ "index": 0, "embedding": [0.4, 0.5] }],
            "usage": { "prompt_tokens": 3 }
        });

        let http_fake = client::fake()
            .with(
                "https://gateway.laravel.test/v1/openai/v1/embeddings",
                client::response().json(&payload),
            )
            .prevent_stray_requests();

        let res = ai::embed("cloud gateway test").provider("laravel-cloud").await.unwrap();
        assert_eq!(res.model, "amazon/nova-2-multimodal-embeddings");
        assert_eq!(res.as_ref(), &[0.4, 0.5]);

        http_fake.assert_sent(|req| {
            let body: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);
            req.header("authorization") == Some("Bearer lc-gw-key")
                && body["model"] == "amazon/nova-2-multimodal-embeddings"
                && body["input"] == json!(["cloud gateway test"])
                && body.get("input_type").is_none()
        });

        ai::embed("wine tours")
            .provider("laravel-cloud")
            .model("baai/bge-m3")
            .for_query()
            .await
            .unwrap();

        http_fake.assert_sent(|req| {
            let body: Value = serde_json::from_slice(req.body()).unwrap();
            body == json!({"model": "baai/bge-m3", "input": ["wine tours"]})
        });

        // Anthropic doesn't offer embeddings...
        let err = ai::embed("no anthropic embeddings")
            .provider("anthropic")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("doesn't support embeddings"), "err: {err}");
    })
    .await;
}

#[tokio::test]
async fn laravel_cloud_embeddings_mix_text_and_media_in_input_order() {
    use ai::Attachment;

    test_app()
        .scope(async || {
            let cloud = || LaravelCloud::with_api_key("lc-gw-key").url("https://gateway.laravel.test");
            let http_fake = client::fake()
                .with(
                    "https://gateway.laravel.test/v1/openai/v1/embeddings",
                    client::sequence()
                        .push(client::response().json(json!({
                            "model": "upstream-id",
                            "data": [
                                {"index": 1, "embedding": [0.2]},
                                {"index": 0, "embedding": [0.1]},
                                {"index": 3, "embedding": [0.4]},
                                {"index": 2, "embedding": [0.3]}
                            ],
                            "usage": {"prompt_tokens": 5}
                        })))
                        .push(client::response().json(json!({
                            "data": [{"index": 0, "embedding": [0.5]}],
                            "usage": {"prompt_tokens": 0}
                        }))),
                )
                .prevent_stray_requests();

            let photo = Attachment::from_bytes(b"photo", "image/jpeg");
            let batch = ai::embeddings(["A vineyard at sunset."])
                .input(photo.clone())
                .input(Attachment::from_bytes(b"sound", "audio/wav"))
                .input(Attachment::from_bytes(b"tour", "video/mp4"))
                .provider(cloud())
                .dimensions(1024)
                .for_document()
                .await
                .unwrap();

            assert_eq!(batch.model, "amazon/nova-2-multimodal-embeddings");
            assert_eq!(batch.usage.input_tokens, 5);
            assert_eq!(
                batch.embeddings.iter().map(|v| v[0]).collect::<Vec<_>>(),
                [0.1, 0.2, 0.3, 0.4]
            );
            http_fake.assert_sent(|req| {
                serde_json::from_slice::<Value>(req.body()).unwrap()
                    == json!({
                        "model": "amazon/nova-2-multimodal-embeddings",
                        "dimensions": 1024,
                        "input_type": "search_document",
                        "input": [
                            "A vineyard at sunset.",
                            {"content_type": "image/jpeg", "base64": "cGhvdG8="},
                            {"content_type": "audio/wav", "base64": "c291bmQ="},
                            {"content_type": "video/mp4", "base64": "dG91cg=="}
                        ]
                    })
            });

            let query = ai::embed(photo).provider(cloud()).for_query().await.unwrap();
            assert_eq!(query.usage.input_tokens, 0);
            assert_eq!(query.as_ref(), &[0.5]);
            http_fake.assert_sent(|req| {
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                body["input_type"] == "search_query"
                    && body["input"] == json!([{"content_type": "image/jpeg", "base64": "cGhvdG8="}])
            });
        })
        .await;
}

#[tokio::test]
async fn laravel_cloud_embeddings_reject_unsupported_inputs_before_upload() {
    use ai::{Attachment, EmbeddingInput};

    test_app()
        .scope(async || {
            let http_fake = client::fake().prevent_stray_requests();
            let cloud = || LaravelCloud::with_api_key("lc-gw-key");
            let photo = Attachment::from_bytes(b"photo", "image/jpeg");

            for (input, reason) in [
                (
                    Attachment::from_url("https://example.com/photo.jpg", "image/jpeg").into(),
                    "remote",
                ),
                (
                    Attachment::from_bytes(b"report", "application/pdf").into(),
                    "application/pdf",
                ),
                (EmbeddingInput::multimodal("caption", [photo.clone()]), "separate"),
                (
                    EmbeddingInput::multimodal("", [photo.clone(), photo.clone()]),
                    "separate",
                ),
            ] {
                let error = ai::embed(input).provider(cloud()).await.unwrap_err();
                assert!(error.to_string().contains(reason), "{error}");
            }

            let error = ai::embed(photo)
                .provider(cloud())
                .model("baai/bge-m3")
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("amazon/nova-2-multimodal-embeddings"),
                "{error}"
            );

            // Each file fits on its own, but their combined base64 size exceeds 10 MiB...
            let files = [1, 2].map(|byte| Attachment::from_bytes(vec![byte; 4 * 1024 * 1024], "video/mp4"));
            let error = ai::embeddings(files).provider(cloud()).await.unwrap_err();
            assert!(error.to_string().contains("10 MiB"), "{error}");
            http_fake.assert_nothing_sent();
        })
        .await;
}

#[tokio::test]
async fn laravel_cloud_classification_sends_clef_criteria_to_the_clef_route() {
    test_app()
        .scope(async || {
            let http_fake = client::fake()
                .with(
                    "https://gateway.laravel.cloud/v1/cloudflare/v1/evaluate",
                    client::response().json(json!({
                        "model": "cloudflare/clef-2",
                        "answers": { "refund": { "type": "noul", "noul": 0.93 } },
                        "usage": { "input_tokens": 40, "output_tokens": 0 }
                    })),
                )
                .prevent_stray_requests();

            for model in ["cloudflare/clef-2", "jev-1.14.0"] {
                ai::classify("I want my money back")
                    .boolean_with(
                        "refund",
                        ai::BooleanQuestion::new("Is this a refund request?")
                            .true_description("Asks for money back")
                            .false_description("General inquiry"),
                    )
                    .provider(LaravelCloud::with_api_key("lc-gw-key"))
                    .model(model)
                    .await
                    .unwrap();
            }

            let sent = http_fake.recorded();
            assert_eq!(sent.len(), 2);
            for (request, _) in &sent {
                let body: Value = serde_json::from_slice(request.body()).unwrap();
                assert_eq!(
                    body["questions"]["refund"]["criteria"],
                    json!({ "true": "Asks for money back", "false": "General inquiry" })
                );
            }
        })
        .await;
}

#[tokio::test]
async fn laravel_cloud_rejects_unsupported_requests_before_sending() {
    use ai::Attachment;

    test_app()
        .scope(async || {
            let http_fake = client::fake().prevent_stray_requests();
            let cloud = || LaravelCloud::with_api_key("lc-gw-key");
            let png = || Attachment::from_bytes(b"png", "image/png");

            let error = ai::classify(png())
                .boolean("red", "Is it red?")
                .provider(cloud())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("needs text"), "{error}");

            for (attachment, reason) in [
                (Attachment::from_bytes(b"gif", "image/gif"), "image/gif"),
                (Attachment::from_url("https://example.com/a.png", "image/png"), "remote"),
            ] {
                let error = ai::classify("A photo")
                    .attach(attachment)
                    .boolean("red", "Is it red?")
                    .provider(cloud())
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains(reason), "{error}");
            }

            for model in ["anthropic/claude-haiku-5-5", "openai/gpt-6.2-sol"] {
                let error = ai::agent("Answer briefly.")
                    .provider(cloud())
                    .model(model)
                    .tools(ai::tools![ai::tools::web_search()])
                    .prompt("Hi")
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("provider tools"), "{error}");
            }

            http_fake.assert_nothing_sent();
        })
        .await;
}

#[tokio::test]
async fn laravel_cloud_embeddings_split_requests_at_96_inputs() {
    test_app()
        .scope(async || {
            let fake = ai::fake_embeddings();
            let response = ai::embeddings((0..97).map(|n| n.to_string()))
                .provider("laravel-cloud")
                .dimensions(4)
                .await
                .unwrap();

            assert_eq!(response.len(), 97);
            let requests = fake.recorded();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].inputs.len(), 96);
            assert_eq!(requests[1].texts(), ["96"]);
        })
        .await;
}

#[tokio::test]
async fn embeddings_use_one_provider_and_report_failures() {
    let generating_count = Arc::new(AtomicUsize::new(0));
    let generated_count = Arc::new(AtomicUsize::new(0));
    let failed_count = Arc::new(AtomicUsize::new(0));
    let g1 = Arc::clone(&generating_count);
    let g2 = Arc::clone(&generated_count);
    let f1 = Arc::clone(&failed_count);

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "openai",
                OpenAi::with_api_key("sk-1").base_url("https://primary.embed.test/v1"),
            );
            ai_cfg.add_provider("resilient", ProviderConfig::failover(["openai", "gemini"]));
            ai_cfg.default_embeddings = "resilient".into();
            config.set(ai_cfg);
        })
        .with_events(move |events, _| {
            events.listen(move |_e: laravel::event::Event<ai::events::GeneratingEmbeddings>| {
                let g1 = Arc::clone(&g1);
                async move {
                    g1.fetch_add(1, Ordering::SeqCst);
                }
            });
            events.listen(move |e: laravel::event::Event<ai::events::EmbeddingsGenerated>| {
                let g2 = Arc::clone(&g2);
                async move {
                    assert_eq!(e.provider, "openai");
                    assert_eq!(e.input_count, 1);
                    g2.fetch_add(1, Ordering::SeqCst);
                }
            });
            events.listen(move |e: laravel::event::Event<ai::events::EmbeddingsFailed>| {
                let f1 = Arc::clone(&f1);
                async move {
                    assert_eq!(e.provider, "openai");
                    assert_eq!(e.model, "text-embedding-3-small");
                    f1.fetch_add(1, Ordering::SeqCst);
                }
            });
        })
        .create();

    app.scope(async || {
        let http = client::fake()
            .with(
                "https://primary.embed.test/v1/embeddings",
                client::sequence()
                    .push(
                        client::response()
                            .status(429)
                            .body(r#"{"error":{"message":"rate limit exceeded"}}"#),
                    )
                    .push(json!({"data": [{"embedding": [0.9, 0.1]}]})),
            )
            .prevent_stray_requests();

        let err = ai::embed("wine").provider("openai").cache().await.unwrap_err();
        assert!(err.is::<ai::RateLimited>());
        let res = ai::embed("wine").provider("openai").cache().await.unwrap();
        assert_eq!(res.provider, "openai");
        assert_eq!(res.as_ref(), &[0.9, 0.1]);

        for target in [
            ProviderTarget::from("resilient"),
            ai::failover(["openai", "gemini"]),
            ProviderConfig::failover(["openai", "gemini"]).into(),
        ] {
            let err = ai::embed("wine").provider(target).cache().await.unwrap_err();
            assert!(err.to_string().contains("failover"), "{err}");
        }
        let fake = ai::fake_embeddings();
        let err = ai::embeddings(["wine", "rust"]).cache().await.unwrap_err();
        assert!(err.to_string().contains("failover"));
        fake.assert_nothing_generated();
        http.assert_sent_count(2);
        assert_eq!(generating_count.load(Ordering::SeqCst), 2);
        assert_eq!(generated_count.load(Ordering::SeqCst), 1);
        assert_eq!(failed_count.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn embedding_caches_isolate_fakes_and_use_effective_provider_options() {
    test_app()
        .scope(async || {
            let http = client::fake()
                .with("https://alias.test/*", json!({"embedding":{"values":[0.5]}}))
                .prevent_stray_requests();
            let provider = ProviderTarget::from(Gemini::with_api_key("test").base_url("https://alias.test/v1beta"))
                .with_name("alias");
            let request = |title: &str| {
                ai::embed("article")
                    .provider(provider.clone())
                    .for_document()
                    .provider_option("gemini", "title", json!(title))
                    .cache()
            };

            let fake = ai::fake_embeddings().reply([[0.1]]);
            assert_eq!(request("wine").await.unwrap().as_ref(), &[0.1]);
            assert!(request("wine").cache_store("memory").await.unwrap().cached);
            drop(fake);

            assert_eq!(request("wine").await.unwrap().as_ref(), &[0.5]);
            assert!(!request("rust").await.unwrap().cached);
            assert!(request("rust").await.unwrap().cached);
            http.assert_sent_count(2);
            http.assert_sent(|req| {
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                body["content"]["parts"][0]["text"] == "title: rust | text: article" && body.get("title").is_none()
            });
            let fake = ai::fake_embeddings().reply([[0.2]]);
            assert_eq!(request("wine").await.unwrap().as_ref(), &[0.2]);
            fake.assert_generated_times(1);
        })
        .await;
}

#[tokio::test]
async fn embeddings_individual_and_batch_caching_and_header_exclusion() {
    use laravel::time::ToSpan;

    let app = test_app();
    app.scope(async || {
        let fake = ai::fake_embeddings();

        // 1. Seed cache with ["alpha", "beta"]...
        let first = ai::embeddings(["alpha", "beta"])
            .dimensions(16)
            .header("X-Trace", "req-1")
            .cache()
            .await
            .unwrap();
        assert_eq!(first.cache_hits, 0);
        assert_eq!(first.cache_misses, 2);
        assert!(first.usage.input_tokens > 0);
        fake.assert_generated_times(1);

        // 2. Partial hit: "beta" is cached (even with a different header!), only "gamma" is fetched...
        let second = ai::embeddings(["beta", "gamma"])
            .dimensions(16)
            .header("X-Trace", "req-2")
            .cache_for(1.hour())
            .await
            .unwrap();
        assert_eq!(second.cache_hits, 1);
        assert_eq!(second.cache_misses, 1);
        assert_eq!(second.embeddings[0], first.embeddings[1]);
        fake.assert_generated_times(2);
        assert_eq!(fake.recorded()[1].texts(), vec!["gamma"]);

        // 3. Full cache hit reports 0 tokens and makes no provider call...
        let third = ai::embeddings(["alpha", "gamma"]).dimensions(16).cache().await.unwrap();
        assert_eq!(third.cache_hits, 2);
        assert_eq!(third.cache_misses, 0);
        assert_eq!(third.usage.input_tokens, 0);
        assert_eq!(third.embeddings[0], first.embeddings[0]);
        assert_eq!(third.embeddings[1], second.embeddings[1]);
        fake.assert_generated_times(2);

        // 4. Different purpose partitions the cache key...
        let query_purpose = ai::embed("alpha").dimensions(16).for_query().cache().await.unwrap();
        assert!(!query_purpose.cached);
        fake.assert_generated_times(3);
    })
    .await;

    // 5. Batch caching mode (`individually = false`) and `.without_cache()`...
    let batch_cache_app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.embeddings_cache = ai_cfg.embeddings_cache.enabled(true).individually(false);
            config.set(ai_cfg);
        })
        .create();

    batch_cache_app
        .scope(async || {
            let fake = ai::fake_embeddings();

            let first = ai::embeddings(["one", "two"]).dimensions(8).await.unwrap();
            assert_eq!(first.cache_hits, 0);
            fake.assert_generated_times(1);

            // Same batch hits the single batch key...
            let second = ai::embeddings(["one", "two"]).dimensions(8).await.unwrap();
            assert_eq!(second.cache_hits, 2);
            assert_eq!(second.embeddings, first.embeddings);
            fake.assert_generated_times(1);

            // Reordered batch misses in batch mode...
            let third = ai::embeddings(["two", "one"]).dimensions(8).await.unwrap();
            assert_eq!(third.cache_hits, 0);
            fake.assert_generated_times(2);

            // `.without_cache()` bypasses global caching...
            let bypassed = ai::embeddings(["one", "two"])
                .dimensions(8)
                .without_cache()
                .await
                .unwrap();
            assert_eq!(bypassed.cache_hits, 0);
            fake.assert_generated_times(3);
        })
        .await;
}

#[tokio::test]
async fn embeddings_deduplication_chunked_concurrency_and_streaming() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "local",
                OpenAiCompatible::new("https://chunk.embed.test/v1").embedding_model("embed-1"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        // Deduplication within a batch...
        let fake = ai::fake_embeddings();
        let deduped = ai::embeddings(["alpha", "beta", "alpha"]).dimensions(8).await.unwrap();
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped.embeddings[0], deduped.embeddings[2]);
        assert_eq!(fake.recorded()[0].texts(), vec!["alpha", "beta"]);

        let raw = ai::embeddings(["alpha", "beta", "alpha"])
            .dimensions(8)
            .deduplicate(false)
            .await
            .unwrap();
        assert_eq!(raw.len(), 3);
        assert_eq!(fake.recorded()[1].texts(), vec!["alpha", "beta", "alpha"]);
        drop(fake);

        // Chunked concurrent HTTP execution preserving exact order...
        let http_fake = client::fake()
            .with(
                "https://chunk.embed.test/v1/embeddings",
                client::sequence()
                    .push(client::response().json(json!({
                        "model": "embed-1",
                        "data": [
                            { "index": 0, "embedding": [1.0] },
                            { "index": 1, "embedding": [2.0] }
                        ],
                        "usage": { "prompt_tokens": 2 }
                    })))
                    .push(client::response().json(json!({
                        "model": "embed-1",
                        "data": [
                            { "index": 0, "embedding": [3.0] },
                            { "index": 1, "embedding": [4.0] }
                        ],
                        "usage": { "prompt_tokens": 2 }
                    })))
                    .push(client::response().json(json!({
                        "model": "embed-1",
                        "data": [
                            { "index": 0, "embedding": [5.0] }
                        ],
                        "usage": { "prompt_tokens": 1 }
                    }))),
            )
            .prevent_stray_requests();

        let batch = ai::embeddings(["a", "b", "c", "d", "e"])
            .provider("local")
            .batch(2)
            .concurrency(3)
            .await
            .unwrap();
        assert_eq!(
            batch.embeddings.iter().map(|v| v[0]).collect::<Vec<_>>(),
            [1., 2., 3., 4., 5.]
        );
        assert_eq!(batch.usage.input_tokens, 5);
        assert_eq!(http_fake.recorded().len(), 3);
    })
    .await;
}

#[tokio::test]
async fn embedding_stream_yields_the_first_completed_batch_with_its_original_offset() {
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_events(move |events, _| {
            events.listen(move |event: laravel::event::Event<ai::events::GeneratingEmbeddings>| {
                let gate = gate.clone();
                async move {
                    if event.input_count == 2 {
                        gate.notified().await;
                    }
                }
            });
        })
        .create();

    app.scope(async || {
        let fake = ai::fake_embeddings();
        let mut stream = ai::embeddings(["first", "second", "third"])
            .dimensions(4)
            .batch(2)
            .concurrency(2)
            .stream();

        let ready = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("the completed batch should not wait for the first one")
            .unwrap()
            .unwrap();
        assert_eq!(ready.offset, 2);
        assert_eq!(ready.embeddings, [ai::fake_embedding_for("third", 4)]);

        release.notify_one();
        let delayed = stream.next().await.unwrap().unwrap();
        assert_eq!(delayed.offset, 0);
        assert_eq!(
            delayed.embeddings,
            [ai::fake_embedding_for("first", 4), ai::fake_embedding_for("second", 4)]
        );
        assert!(stream.next().await.is_none());
        fake.assert_generated_times(2);
    })
    .await;
}

#[tokio::test]
async fn similarity_search_tool_and_into_vector_sql_compilation() {
    #[cfg(feature = "database")]
    {
        use laravel::db::{self, Vector, col};
        use laravel::model::model;

        #[model(table = "knowledge_docs")]
        struct KnowledgeDoc {
            id: i64,
            title: String,
            published: bool,
            embedding: Vector,
        }

        // Verify IntoVector accepts slices, Vec, Embedding, EmbeddingResponse, &str, String, and typed Columns...
        let emb = ai::Embedding::from([0.1_f32, 0.2, 0.3]);
        let _e1 = db::vector(&emb);
        let _e2 = db::vector(emb.clone());
        let _e3 = db::vector("best wineries in Napa Valley");
        let _q1 = db::table("documents").similar_to("embedding", &emb, 0.4);
        let _q2 = db::table("documents").similar_to("embedding", "best wineries in Napa Valley", 0.4);
        let _q3 = KnowledgeDoc::query().similar_to(KnowledgeDoc::embedding, "best wineries in Napa Valley", 0.4);
        let _d1 = col("embedding").cosine_distance("best wineries in Napa Valley");
        let _d2 = KnowledgeDoc::embedding.cosine_distance("best wineries in Napa Valley");

        // Verify typed model `tools::similarity_search` infers model from column const and converts to Tool...
        let typed_tool: Tool<AnonymousAgent> = ai::tools::similarity_search(KnowledgeDoc::embedding)
            .min_similarity(0.5)
            .limit(5)
            .query(|q| q.filter(KnowledgeDoc::published.eq(true)))
            .description("Search published knowledge documents.")
            .into();
        let _ = Tools::<AnonymousAgent>::new().with(typed_tool);
    }

    let app = test_app();
    app.scope(async || {
        let embed_fake = ai::fake_embeddings();

        // Custom closure similarity search tool inside an Agent tool loop...
        let search_tool = ai::tools::similarity_search_using(
            "search_docs",
            "Search knowledge base articles by semantic similarity.",
            |query| async move {
                let query_vec = ai::embed(query).dimensions(8).for_query().await?;
                let corpus = [
                    ("Napa Guide", ai::fake_embedding_for("Napa wineries", 8)),
                    ("Rust Async", ai::fake_embedding_for("Rust async runtime", 8)),
                ];
                let matched = corpus
                    .iter()
                    .find(|(_, v)| v == &query_vec.embedding)
                    .map(|(title, _)| *title)
                    .into_iter()
                    .collect::<Vec<_>>();
                Ok(matched)
            },
        );

        let agent_fake = ai::fake().script::<AnonymousAgent>([
            Reply::call("search_docs", json!({ "query": "Napa wineries" })),
            Reply::text("Found Napa Guide."),
        ]);

        let reply = ai::agent("Search the knowledge base.")
            .tool(search_tool)
            .prompt("Find guides about Napa wineries")
            .await
            .unwrap();

        assert_eq!(reply.output, "Found Napa Guide.");
        agent_fake.assert_tool_called::<AnonymousAgent>("search_docs");
        embed_fake.assert_generated(|req| req.contains("Napa wineries") && req.purpose == ai::EmbeddingPurpose::Query);
    })
    .await;
}

#[cfg(feature = "database")]
#[tokio::test]
async fn database_text_vector_query_auto_embeds_with_caching_and_deduplication() {
    let url = match std::env::var("LARAVEL_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => url,
        _ => return,
    };

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("DATABASE_URL", &url)
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider("laravel-cloud", LaravelCloud::default().embedding_dimensions(8));
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let fake = ai::fake_embeddings();

        // Ensure pgvector and a temporary test table exist...
        let _ = laravel::db::query!("CREATE EXTENSION IF NOT EXISTS vector")
            .statement()
            .await;
        laravel::db::query!("DROP TABLE IF EXISTS ai_embedding_test_docs")
            .statement()
            .await
            .unwrap();
        laravel::db::query!(
            "CREATE TABLE ai_embedding_test_docs (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL, embedding vector(8))"
        )
        .statement()
        .await
        .unwrap();

        #[laravel::model::model(table = "ai_embedding_test_docs")]
        struct Article {
            id: i64,
            title: String,
            embedding: laravel::db::Vector,
        }

        let wine_vec = ai::fake_embedding_for("Napa Valley wineries", 8);
        let rust_vec = ai::fake_embedding_for("Rust web framework", 8);
        laravel::db::table("ai_embedding_test_docs")
            .insert([
                laravel::db::values! { title: "Napa Guide", embedding: wine_vec },
                laravel::db::values! { title: "Rust Guide", embedding: laravel::db::vector(&rust_vec) },
            ])
            .await
            .unwrap();

        // Query by plain string using `similar_to` — auto-embeds once with `.for_query()` + cache...
        let titles: Vec<String> = laravel::db::table("ai_embedding_test_docs")
            .select(["title"])
            .similar_to("embedding", "Napa Valley wineries", 0.9)
            .limit(5)
            .get()
            .await
            .unwrap();

        assert_eq!(titles, vec!["Napa Guide".to_owned()]);
        // Even though `similar_to` uses the distance in both WHERE and ORDER BY, deduplication...
        // ensures only ONE embedding call was made...
        fake.assert_generated_times(1);
        fake.assert_generated(|req| req.contains("Napa Valley wineries") && req.purpose == ai::EmbeddingPurpose::Query);

        // Running the same query again hits the embedding cache (still 1 provider call)...
        let cached_titles: Vec<String> = laravel::db::table("ai_embedding_test_docs")
            .select(["title"])
            .similar_to("embedding", "Napa Valley wineries", 0.9)
            .limit(5)
            .get()
            .await
            .unwrap();
        assert_eq!(cached_titles, vec!["Napa Guide".to_owned()]);
        fake.assert_generated_times(1);

        let _agent = ai::fake().script::<AnonymousAgent>([
            Reply::call("similarity_search", json!({"query": "Napa Valley wineries"})),
            Reply::text("Napa Guide"),
        ]);
        let reply = ai::agent("Search the guides.")
            .tool(ai::tools::similarity_search(Article::embedding).min_similarity(0.9))
            .prompt("Find wineries.")
            .await
            .unwrap();
        let ToolOutput::Json(rows) = &reply.steps[0].tool_results[0].output else {
            panic!("expected search results")
        };
        assert_eq!(rows, &json!([{"id": 1, "title": "Napa Guide"}]));

        let _ = laravel::db::query!("DROP TABLE IF EXISTS ai_embedding_test_docs")
            .statement()
            .await;
    })
    .await;
}

#[tokio::test]
async fn classification_tier_a_b_and_fakes() {
    let app = test_app();

    app.scope(async || {
        let fake = ai::fake_classification()
            .reply(
                ai::ClassificationReply::new()
                    .boolean("is_urgent", 0.91)
                    .choice_probabilities("department", "shipping", [("billing", 0.12), ("shipping", 0.88)])
                    .score("frustration", 1.85, [0.05, 0.10, 0.85]),
            )
            .reply(ai::ClassificationReply::new().decide(0.95))
            .reply(ai::ClassificationReply::new().choose("technical", 0.92))
            .reply(ai::ClassificationReply::new().rate(2.7, [0.0, 0.1, 0.2, 0.7]));

        // Tier A: multi-question dynamic builder
        let response = ai::classify("My order arrived cracked and I need a replacement today.")
            .boolean("is_urgent", "Does this message convey urgency?")
            .choice(
                "department",
                "Which team should handle this?",
                [
                    ("billing", "Payments, invoicing, refunds"),
                    ("shipping", "Damaged, missing, or delayed deliveries"),
                ],
            )
            .score(
                "frustration",
                "How frustrated is the customer?",
                ["Low", "Medium", "High"],
            )
            .await
            .unwrap();

        assert_eq!(response.provider, "laravel-cloud");
        assert_eq!(response.model, "cloudflare/clef-2");
        assert!(response.boolean("is_urgent").unwrap().is_true());
        assert!(response.boolean("is_urgent").unwrap().is_true_above(0.9));
        assert!(!response.boolean("is_urgent").unwrap().is_true_above(0.95));

        let dept = response.choice("department").unwrap();
        assert_eq!(dept.choice, "shipping");
        assert_eq!(dept.probability_of("billing"), Some(0.12));

        let frustration = response.score("frustration").unwrap();
        assert!((frustration.score - 1.85).abs() < 1e-6);
        assert!((frustration.normalized() - 0.925).abs() < 1e-6);
        assert_eq!(frustration.top_level(), Some(2));
        assert!(response.boolean("department").is_err());
        assert!(response.boolean("missing").is_err());

        // Tier B: single-question shorthands
        let spam = ai::classify("Win a FREE prize now!")
            .decide("Is this spam?")
            .await
            .unwrap();
        assert!(spam.is_true_above(0.9));

        let team = ai::classify("App crashes on login")
            .choose("Which team?", ["billing", "technical", "sales"])
            .await
            .unwrap();
        assert_eq!(team.choice, "technical");

        let quality = ai::classify("Detailed, step-by-step guide")
            .rate("Rate actionability", 4usize)
            .await
            .unwrap();
        assert!(quality.meets(2.5));
        assert!(quality.meets_normalized(0.8));

        fake.assert_classified_times(4);
        fake.assert_classified(|req| req.contains("cracked") && req.has_question("department"));

        // Default neutral answers when no more scripted replies remain
        let default_reply = ai::classify("Neutral text")
            .boolean("flag", "Check flag")
            .await
            .unwrap();
        assert!((default_reply.boolean("flag").unwrap().probability - 0.5).abs() < 1e-6);
    })
    .await;
}

#[tokio::test]
async fn classification_tier_c_derive_choice_and_classify() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, ai::Choice)]
    enum Department {
        /// Payments, invoicing, refunds
        Billing,
        /// Bugs, outages, integrations
        TechnicalSupport,
        #[choice(rename = "vip")]
        Enterprise,
    }

    #[derive(Debug, ai::Classify)]
    struct TicketTriage {
        /// Does this message convey urgency?
        is_urgent: ai::BooleanAnswer,

        /// Does the customer threaten to cancel?
        #[classify(threshold = 0.8)]
        churn_risk: bool,

        /// Which team should handle this?
        department: ai::ChoiceAnswer<Department>,

        /// Secondary escalation target
        #[classify(key = "escalation")]
        fallback_team: Department,

        /// How frustrated is the customer?
        #[classify(levels = ["Calm", "Annoyed", "Furious"])]
        frustration: ai::ScoreAnswer,

        /// How clear is the issue report?
        #[classify(levels = 5, normalized)]
        clarity: f64,
    }

    let app = test_app();

    app.scope(async || {
        let fake = ai::fake_classification()
            .reply(
                ai::ClassificationReply::new()
                    .boolean("is_urgent", 0.94)
                    .boolean("churn_risk", 0.72) // below 0.8 threshold -> false
                    .choice_probabilities(
                        "department",
                        "technical_support",
                        [("billing", 0.05), ("technical_support", 0.90), ("vip", 0.05)],
                    )
                    .choice("escalation", "vip", 0.81)
                    .score("frustration", 1.9, [0.02, 0.06, 0.92])
                    .score("clarity", 3.0, [0.0, 0.0, 0.1, 0.8, 0.1]),
            )
            .reply(ai::ClassificationReply::new().choose("billing", 0.96))
            .prevent_stray_classifications();

        let triage = ai::classify_as::<TicketTriage>("Production is down!").await.unwrap();
        assert!(triage.is_urgent.is_true_above(0.9));
        assert!(!triage.churn_risk);
        assert_eq!(triage.department.choice, Department::TechnicalSupport);
        assert_eq!(triage.department.probability_for(&Department::Billing), Some(0.05));
        assert_eq!(triage.fallback_team, Department::Enterprise);
        assert_eq!(triage.frustration.top_level(), Some(2));
        assert!((triage.clarity - 0.75).abs() < 1e-6);

        let single = ai::classify("Refund my invoice")
            .choose_enum::<Department>("Which department?")
            .await
            .unwrap();
        assert_eq!(single.choice, Department::Billing);

        fake.assert_classified_times(2);
        let recorded = fake.recorded();
        let questions = &recorded[0].questions;
        assert_eq!(questions.len(), 6);
        assert!(matches!(
            &questions[2],
            (k, ai::Question::Choice { options, .. })
                if k == "department"
                    && options.len() == 3
                    && options[0].key == "billing"
                    && options[0].description.as_deref() == Some("Payments, invoicing, refunds")
                    && options[1].key == "technical_support"
                    && options[2].key == "vip"
        ));
    })
    .await;
}

#[tokio::test]
async fn classification_wire_formats_events_and_failover() {
    let mut ai_config = laravel::config::ai::Ai::default();
    ai_config.add_provider(
        "laravel-cloud",
        laravel::config::ai::LaravelCloud::with_api_key("lc-test-key"),
    );
    ai_config.add_provider("typesafe", laravel::config::ai::TypeSafe::with_api_key("ts-test-key"));
    ai_config.add_provider("gemini", laravel::config::ai::Gemini::with_api_key("gem-test-key"));

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        let events_fake = laravel::event::fake();
        let http = client::fake()
            .with(
                "https://gateway.laravel.cloud/v1/cloudflare/v1/evaluate",
                client::sequence()
                    .push(client::response().json(json!({
                        "model": "cloudflare/clef-2",
                        "answers": {
                            "positive": { "type": "noul", "noul": 0.9889 },
                            "department": {
                                "type": "choice",
                                "choice": "shipping",
                                "probabilities": { "billing": 0.4811, "shipping": 0.5189 },
                                "confidence": 0.0014
                            },
                            "satisfaction": {
                                "type": "score",
                                "score": 1.9327,
                                "legend": { "0": "Low", "1": "Medium", "2": "High" },
                                "probabilities": { "0": 0.0075, "1": 0.0523, "2": 0.9402 },
                                "confidence": 0.8301
                            }
                        },
                        "usage": { "input_tokens": 290, "output_tokens": 0 }
                    })))
                    // Second call triggers failover (503) to Gemini
                    .push(
                        client::response()
                            .status(503)
                            .json(json!({ "error": { "message": "overloaded" } })),
                    ),
            )
            .with(
                "https://api.typesafe.ai/v1/systemone",
                client::response().json(json!({
                    "answers": {
                        "safe": { "type": "noul", "noul": 0.97, "confidence": 0.94 }
                    },
                    "usage": { "input_tokens": 64, "output_tokens": 0 }
                })),
            )
            .with(
                "https://generativelanguage.googleapis.com/v1beta/decisions",
                client::response().json(json!({
                    "answers": {
                        "answer": { "type": "noul", "noul": 0.89, "confidence": 0.78 }
                    },
                    "usage": { "total_input_tokens": 42, "total_output_tokens": 0 }
                })),
            )
            .prevent_stray_requests();

        // 1. Laravel Cloud Clef 2 (default provider)
        let lc = ai::classify("Great product, arrived a day early.")
            .boolean("positive", "Is this review positive?")
            .choice(
                "department",
                "Which team?",
                [("billing", "Payments"), ("shipping", "Delivery")],
            )
            .score("satisfaction", "Rate satisfaction", ["Low", "Medium", "High"])
            .await
            .unwrap();

        assert_eq!(lc.provider, "laravel-cloud");
        assert_eq!(lc.model, "cloudflare/clef-2");
        assert_eq!(lc.usage.input_tokens, 290);
        assert_eq!(lc.usage.output_tokens, 0);
        assert!(lc.boolean("positive").unwrap().is_true_above(0.98));
        assert_eq!(lc.choice("department").unwrap().choice, "shipping");
        assert_eq!(lc.score("satisfaction").unwrap().top_label(), Some("High"));
        assert_eq!(lc.score("satisfaction").unwrap().legend, vec!["Low", "Medium", "High"]);

        // 2. TypeSafe Jev with JSON context + image attachment
        let ts = ai::classify("Check this upload")
            .context(&json!({ "user_id": 7 }))
            .attach(ai::Attachment::from_bytes([137, 80, 78, 71], "image/png"))
            .boolean("safe", "Is this content safe?")
            .provider("typesafe")
            .await
            .unwrap();
        assert_eq!(ts.provider, "typesafe");
        assert_eq!(ts.model, "jev-1.14.0");
        assert!(ts.boolean("safe").unwrap().is_true_above(0.95));

        let sent = http.sent();
        assert_eq!(sent[1].header("typesafe-danger-zone-images"), Some("true"));
        let body: Value = serde_json::from_slice(sent[1].body()).unwrap();
        assert_eq!(body["model"], "jev-1.14.0");
        assert_eq!(
            body["state"]["input"],
            json!({"input": "Check this upload", "context": {"user_id": 7}})
        );
        assert!(body.get("images").is_none());
        let reference = body["state"]["images"][0].as_str().unwrap();
        assert_eq!(
            body["assets"][reference],
            json!({"type": "image", "format": "png", "data_base64": "iVBORw=="})
        );

        // 3. Failover from Laravel Cloud (503) to Gemini Decisions API
        let gem = ai::classify("Urgent outage!")
            .decide("Is this an outage?")
            .provider(ai::failover(["laravel-cloud", "gemini"]))
            .await
            .unwrap();
        assert_eq!(gem.provider, "gemini");
        assert_eq!(gem.model, "gemini-decision-2");
        assert!(gem.is_true_above(0.85));
        assert_eq!(gem.usage.input_tokens, 42);

        events_fake.assert_dispatched_times::<ai::events::Classifying>(3);
        events_fake.assert_dispatched_times::<ai::events::Classified>(3);
        events_fake.assert_dispatched_times::<ai::events::ClassificationFailed>(0);
        http.assert_sent_count(4);
    })
    .await;
}

#[tokio::test]
async fn classification_failure_reports_usage_when_an_answer_is_missing() {
    test_app()
        .scope(async || {
            let events = laravel::event::fake();
            let _http = client::fake()
                .with(
                    "https://gateway.laravel.cloud/*",
                    client::response().json(json!({
                        "answers": {"billing": {"type": "noul", "noul": 0.98}},
                        "usage": {"input_tokens": 120, "output_tokens": 3}
                    })),
                )
                .prevent_stray_requests();

            let error = ai::classify("I was charged twice.")
                .boolean("billing", "Is this about billing?")
                .boolean("urgent", "Is this urgent?")
                .provider(LaravelCloud::with_api_key("lc-test-key"))
                .await
                .unwrap_err();

            let usage = Some(Usage {
                input_tokens: 120,
                output_tokens: 3,
                ..Usage::default()
            });
            assert_eq!(error.downcast_ref::<ai::ProviderError>().unwrap().usage, usage);
            let failed = events.dispatched::<ai::events::ClassificationFailed>();
            assert_eq!(failed.len(), 1);
            assert_eq!(
                failed[0].invocation_id,
                events.dispatched::<ai::events::Classifying>()[0].invocation_id
            );
            assert_eq!(failed[0].question_count, 2);
            assert_eq!(failed[0].error, error.to_string());
            assert_eq!(failed[0].usage, usage);
            events.assert_dispatched_times::<ai::events::Classified>(0);
        })
        .await;
}

#[tokio::test]
async fn classification_failure_identifies_the_last_provider_without_inventing_usage() {
    test_app()
        .scope(async || {
            let events = laravel::event::fake();
            let http = client::fake()
                .with("https://gateway.laravel.cloud/*", client::response().status(503))
                .with("https://api.typesafe.ai/v1/systemone", client::response().status(500))
                .prevent_stray_requests();

            let error = ai::classify("I was charged twice.")
                .decide("Is this about billing?")
                .provider(ai::failover([
                    ProviderTarget::from(LaravelCloud::with_api_key("lc-test-key")),
                    ProviderTarget::from(laravel::config::ai::TypeSafe::with_api_key("ts-test-key")),
                ]))
                .await
                .unwrap_err();

            http.assert_sent_count(2);
            let sent = http.sent();
            assert_eq!(sent[1].header("typesafe-danger-zone-images"), None);
            let body: Value = serde_json::from_slice(sent[1].body()).unwrap();
            assert_eq!(body["state"], "I was charged twice.");
            assert!(body.get("assets").is_none());
            let failed = events.dispatched::<ai::events::ClassificationFailed>();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].provider, "typesafe");
            assert_eq!(failed[0].model, "jev-1.14.0");
            assert_eq!(failed[0].error, error.to_string());
            assert_eq!(failed[0].usage, None);
        })
        .await;
}

#[tokio::test]
#[ignore = "requires TYPESAFE_API_KEY and live network access"]
async fn classification_live_typesafe() {
    let provider = laravel::config::ai::TypeSafe::with_api_key(std::env::var("TYPESAFE_API_KEY").unwrap());
    test_app()
        .scope(async || {
            let billing = ai::classify("I was charged twice for the same order.")
                .decide("Is this a billing issue?")
                .provider(provider.clone())
                .await
                .unwrap();
            assert!(billing.is_true());
            assert_eq!(billing.model, "jev-1.14.0");
            assert!(billing.usage.input_tokens > 0);

            for (image, red) in [
                (include_bytes!("fixtures/red.png").as_slice(), true),
                (include_bytes!("fixtures/blue.png").as_slice(), false),
            ] {
                let answer = ai::classify("Check this upload")
                    .attach(ai::Attachment::from_bytes(image, "image/png"))
                    .decide("Is the image mostly red?")
                    .provider(provider.clone())
                    .await
                    .unwrap();
                assert_eq!(answer.is_true(), red, "probability: {}", answer.probability);
            }
        })
        .await;
}

#[tokio::test]
#[ignore = "requires LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY and live network access"]
async fn classification_live_laravel_cloud_clef_2() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, ai::Choice)]
    enum TicketTeam {
        /// Payments, invoices, charges, and refunds
        Billing,
        /// Damaged packages, missing items, or delivery issues
        Shipping,
        /// Software bugs, logins, or API errors
        Technical,
    }

    #[derive(Debug, ai::Classify)]
    struct LiveTriage {
        /// Does this message describe a damaged or defective item?
        is_damaged: ai::BooleanAnswer,

        /// Which support team should handle this ticket?
        team: ai::ChoiceAnswer<TicketTeam>,

        /// Rate the customer's frustration level.
        #[classify(levels = ["Calm", "Frustrated", "Very angry"])]
        frustration: ai::ScoreAnswer,
    }

    let api_key = std::env::var("LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY")
        .expect("set LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY to run live gateway test");

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "laravel-cloud",
                laravel::config::ai::LaravelCloud::with_api_key(api_key),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // Tier A: dynamic multi-question
        let dynamic = ai::classify("Great product, arrived a day early and works perfectly!")
            .boolean("positive", "Is this review positive?")
            .score("satisfaction", "Rate customer satisfaction", ["Low", "Medium", "High"])
            .await
            .unwrap();
        assert!(dynamic.boolean("positive").unwrap().is_true_above(0.8));
        assert!(dynamic.score("satisfaction").unwrap().meets_normalized(0.7));
        assert!(dynamic.usage.input_tokens > 0);
        assert_eq!(dynamic.usage.output_tokens, 0);

        // Tier B: single-question shorthand
        let spam = ai::classify("Click here to claim your FREE $1,000,000 wire transfer now!!!")
            .decide("Is this message spam?")
            .await
            .unwrap();
        assert!(spam.is_true_above(0.8));

        // Tier C: strongly-typed derive struct + enum
        let triage = ai::classify_as::<LiveTriage>(
            "The ceramic mug I ordered arrived shattered into pieces! This is unacceptable, send a replacement immediately.",
        )
        .await
        .unwrap();
        assert!(triage.is_damaged.is_true_above(0.8));
        assert_eq!(triage.team.choice, TicketTeam::Shipping);
        assert!(triage.frustration.meets_normalized(0.5));
    })
    .await;
}

#[tokio::test]
async fn image_generation_openai_gemini_xai_failover_events_and_storage() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "openai",
                laravel::config::ai::OpenAi::with_api_key("test-openai-key").base_url("https://openai.test/v1"),
            );
            ai_config.add_provider(
                "gemini",
                laravel::config::ai::Gemini::with_api_key("test-gemini-key").base_url("https://gemini.test/v1beta"),
            );
            ai_config.add_provider(
                "xai",
                laravel::config::ai::Xai::with_api_key("test-xai-key").base_url("https://xai.test/v1"),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // Valid 1x1 PNG in base64
        const PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

        let _http = client::fake()
            .with(
                "https://openai.test/v1/images/generations",
                move |req: &client::Request| {
                    let body: Value = serde_json::from_slice(req.body()).unwrap();
                    assert_eq!(body["model"], "gpt-image-2.6-flare");
                    assert_eq!(body["prompt"], "A sunrise over mountains");
                    assert_eq!(body["size"], "1536x1024");
                    assert_eq!(body["quality"], "high");
                    assert_eq!(body["background"], "transparent");
                    assert_eq!(req.header("authorization"), Some("Bearer test-openai-key"));
                    client::response().json(json!({
                        "data": [{ "b64_json": PNG_B64, "revised_prompt": "A golden sunrise over alpine peaks" }],
                        "output_format": "png",
                        "usage": {
                            "input_tokens": 12,
                            "output_tokens": 48,
                            "input_tokens_details": { "image_tokens": 0 },
                            "output_tokens_details": { "image_tokens": 48 }
                        }
                    }))
                },
            )
            .with("https://openai.test/v1/images/edits", move |req: &client::Request| {
                assert_eq!(req.data()["prompt"], "Make the sky purple");
                assert!(req.files().iter().any(|f| f.name() == "image[]"));
                assert!(req.files().iter().any(|f| f.name() == "mask"));
                client::response().json(json!({
                    "data": [{ "b64_json": PNG_B64 }],
                    "output_format": "png"
                }))
            })
            .with(
                "https://gemini.test/v1beta/interactions*",
                move |req: &client::Request| {
                    assert_eq!(req.header("x-goog-api-key"), Some("test-gemini-key"));
                    let body: Value = serde_json::from_slice(req.body()).unwrap();
                    assert_eq!(body["model"], "gemini-nano-banana-3");
                    assert_eq!(body["response_format"]["type"], "image");
                    assert_eq!(body["response_format"]["aspect_ratio"], "16:9");
                    assert_eq!(body["response_format"]["image_size"], "2K");
                    client::response().json(json!({
                        "steps": [{
                            "type": "model_output",
                            "content": [{
                                "type": "image",
                                "data": PNG_B64,
                                "mime_type": "image/png"
                            }]
                        }],
                        "usage": {
                            "total_input_tokens": 25,
                            "total_output_tokens": 1290,
                            "input_tokens_by_modality": [{ "modality": "IMAGE", "tokens": 10 }],
                            "output_tokens_by_modality": [{ "modality": "IMAGE", "tokens": 1290 }]
                        }
                    }))
                },
            )
            .with(
                "https://xai.test/v1/images/generations",
                move |req: &client::Request| {
                    assert_eq!(req.header("authorization"), Some("Bearer test-xai-key"));
                    let body: Value = serde_json::from_slice(req.body()).unwrap();
                    assert_eq!(body["model"], "grok-imagine-image-2.0");
                    assert_eq!(body["aspect_ratio"], "1:1");
                    assert_eq!(body["resolution"], "2k");
                    assert_eq!(body["response_format"], "b64_json");
                    assert_eq!(body["n"], 2);
                    client::response().json(json!({
                        "data": [
                            { "b64_json": PNG_B64, "mime_type": "image/png" },
                            { "b64_json": PNG_B64, "mime_type": "image/png" }
                        ]
                    }))
                },
            )
            .with("https://xai.test/v1/images/edits", move |req: &client::Request| {
                assert_eq!(req.header("authorization"), Some("Bearer test-xai-key"));
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                assert_eq!(body["model"], "grok-imagine-image-2.0");
                if body["prompt"] == "Blocked prompt" {
                    return client::response().json(json!({
                        "data": [{ "respect_moderation": false }]
                    }));
                }
                if body["prompt"] == "Combine both" {
                    assert_eq!(body["images"].as_array().unwrap().len(), 2);
                    assert_eq!(body["images"][0]["type"], "image_url");
                } else {
                    assert_eq!(body["image"]["type"], "image_url");
                    assert!(
                        body["image"]["url"]
                            .as_str()
                            .unwrap()
                            .starts_with("data:image/png;base64,")
                    );
                }
                client::response().json(json!({
                    "data": [{ "b64_json": PNG_B64, "mime_type": "image/jpeg" }]
                }))
            })
            .prevent_stray_requests();

        let events_fake = laravel::event::fake();
        let _local_disk = laravel::storage::fake("local");
        let _public_disk = laravel::storage::fake("public");

        let openai_img = ai::image("A sunrise over mountains")
            .landscape()
            .quality(ai::ImageQuality::High)
            .provider_option("openai", "background", json!("transparent"))
            .provider("openai")
            .await
            .unwrap();
        assert_eq!(openai_img.provider, "openai");
        assert_eq!(openai_img.model, "gpt-image-2.6-flare");
        assert_eq!(openai_img.mime_type(), "image/png");
        assert_eq!(openai_img.usage.image_output_tokens, Some(48));
        assert!(openai_img.bytes().starts_with(b"\x89PNG"));

        let stored_path = openai_img.store("generated").await.unwrap();
        assert!(stored_path.starts_with("generated/"));
        assert!(stored_path.ends_with(".png"));
        assert_eq!(
            laravel::storage::get(&stored_path).await.unwrap().as_ref(),
            openai_img.bytes()
        );

        let public_path = openai_img.store_as("banners", "hero.png").disk("public").await.unwrap();
        assert_eq!(public_path, "banners/hero.png");
        assert_eq!(
            laravel::storage::disk("public")
                .unwrap()
                .get("banners/hero.png")
                .await
                .unwrap()
                .as_ref(),
            openai_img.bytes()
        );

        let edited = ai::image("Make the sky purple")
            .attach(ai::Attachment::from_bytes(openai_img.bytes(), "image/png"))
            .mask(ai::Attachment::from_bytes(openai_img.bytes(), "image/png"))
            .provider("openai")
            .await
            .unwrap();
        assert_eq!(edited.len(), 1);

        let gemini_img = ai::image("A cinematic harbor")
            .size("16:9")
            .quality(ai::ImageQuality::Medium)
            .await
            .unwrap();
        assert_eq!(gemini_img.provider, "gemini");
        assert_eq!(gemini_img.usage.image_input_tokens, Some(10));
        assert_eq!(gemini_img.usage.image_output_tokens, Some(1290));

        let xai_img = ai::image("Two minimal logos")
            .square()
            .quality(ai::ImageQuality::High)
            .provider_option("xai", "n", json!(2))
            .provider("xai")
            .await
            .unwrap();
        assert_eq!(xai_img.provider, "xai");
        assert_eq!(xai_img.len(), 2);
        assert_eq!(xai_img.mime_type(), "image/png");

        let xai_edited = ai::image("Make it neon")
            .attach(ai::Attachment::from_bytes(xai_img.bytes(), "image/png"))
            .provider("xai")
            .await
            .unwrap();
        assert_eq!(xai_edited.mime_type(), "image/jpeg");

        let xai_multi = ai::image("Combine both")
            .attachments([
                ai::Attachment::from_bytes(xai_img.bytes(), "image/png"),
                ai::Attachment::from_url("https://example.com/ref.png", "image/png"),
            ])
            .provider("xai")
            .await
            .unwrap();
        assert_eq!(xai_multi.len(), 1);

        let blocked = ai::image("Blocked prompt")
            .attach(ai::Attachment::from_bytes(xai_img.bytes(), "image/png"))
            .provider("xai")
            .await;
        assert!(blocked.is_err());

        events_fake.assert_dispatched_times::<ai::events::GeneratingImage>(7);
        events_fake.assert_dispatched_times::<ai::events::ImageGenerated>(6);
        events_fake.assert_dispatched_times::<ai::events::ImageFailed>(1);
    })
    .await;
}

#[tokio::test]
async fn image_failover_falls_back_on_rate_limit_and_dispatches_failure_event() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "openai",
                laravel::config::ai::OpenAi::with_api_key("test-openai-key").base_url("https://openai.test/v1"),
            );
            ai_config.add_provider(
                "xai",
                laravel::config::ai::Xai::with_api_key("test-xai-key").base_url("https://xai.test/v1"),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        const PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

        let _http = client::fake()
            .with(
                "https://openai.test/v1/images/generations",
                client::response()
                    .status(429)
                    .json(json!({ "error": { "message": "rate limited" } })),
            )
            .with(
                "https://xai.test/v1/images/generations",
                client::response().json(json!({ "data": [{ "b64_json": PNG_B64 }] })),
            )
            .prevent_stray_requests();
        let events_fake = laravel::event::fake();

        let response = ai::image("A lighthouse")
            .provider(ai::failover(["openai", "xai"]))
            .await
            .unwrap();
        assert_eq!(response.provider, "xai");
        assert_eq!(response.model, "grok-imagine-image-2.0");

        // Failover succeeded on the second provider, so only ImageGenerated fires
        events_fake.assert_not_dispatched::<ai::events::ImageFailed>();
        events_fake.assert_dispatched_times::<ai::events::ImageGenerated>(1);

        // When every provider in the failover list fails, ImageFailed fires once
        let _http_all_fail = client::fake()
            .with(
                "https://openai.test/v1/images/generations",
                client::response()
                    .status(429)
                    .json(json!({ "error": { "message": "rate limited" } })),
            )
            .with(
                "https://xai.test/v1/images/generations",
                client::response()
                    .status(503)
                    .json(json!({ "error": { "message": "unavailable" } })),
            )
            .prevent_stray_requests();
        assert!(
            ai::image("Will fail")
                .provider(ai::failover(["openai", "xai"]))
                .await
                .is_err()
        );
        events_fake.assert_dispatched_times::<ai::events::ImageFailed>(1);
    })
    .await;
}

#[tokio::test]
async fn audio_generation_openai_gemini_eleven_failover_and_storage() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "openai",
                laravel::config::ai::OpenAi::with_api_key("test-openai-key").base_url("https://openai.test/v1"),
            );
            ai_config.add_provider(
                "gemini",
                laravel::config::ai::Gemini::with_api_key("test-gemini-key").base_url("https://gemini.test/v1beta"),
            );
            ai_config.add_provider(
                "eleven",
                laravel::config::ai::ElevenLabs::with_api_key("test-eleven-key").base_url("https://eleven.test/v1"),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        let _http = client::fake()
            .with("https://openai.test/v1/audio/speech", |req: &client::Request| {
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                assert_eq!(body["model"], "gpt-4o-mini-tts");
                assert_eq!(body["voice"], "alloy");
                assert_eq!(body["input"], "Welcome to Laravel.");
                assert_eq!(body["instructions"], "Speak warmly.");
                assert_eq!(body["response_format"], "mp3");
                client::response()
                    .body(b"FAKE-MP3-BYTES".as_slice())
                    .header("content-type", "audio/mpeg")
            })
            .with("https://gemini.test/v1beta/interactions*", |req: &client::Request| {
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                assert_eq!(body["model"], "gemini-3.8-flash-lite-tts");
                assert_eq!(body["response_format"]["type"], "audio");
                assert_eq!(body["generation_config"]["speech_config"][0]["voice"], "Puck");
                assert_eq!(body["input"], "Speak calmly.\n\nHello Gemini.");
                client::response().json(json!({
                    "steps": [{
                        "type": "model_output",
                        "content": [{
                            "type": "audio",
                            "data": "AQIDBA==",
                            "sample_rate": 24000,
                            "channels": 1
                        }]
                    }],
                    "usage": { "total_input_tokens": 5, "total_output_tokens": 100 }
                }))
            })
            .with("https://eleven.test/v1/text-to-speech/*", |req: &client::Request| {
                assert_eq!(req.header("xi-api-key"), Some("test-eleven-key"));
                assert!(
                    req.url().contains("/text-to-speech/XrExE9yKIg1WjnnlVkGX"),
                    "unexpected URL: {}",
                    req.url()
                );
                assert!(
                    req.url().contains("output_format=mp3_44100_128"),
                    "expected output_format query param, got: {}",
                    req.url()
                );
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                assert_eq!(body["model_id"], "eleven_multilingual_v2");
                assert_eq!(body["text"], "Hello ElevenLabs.");
                assert_eq!(body["voice_settings"]["stability"], 0.6);
                assert!(body.get("output_format").is_none());
                client::response()
                    .body(b"ELEVEN-MP3".as_slice())
                    .header("content-type", "audio/mpeg")
            })
            .prevent_stray_requests();

        let events_fake = laravel::event::fake();
        let _local = laravel::storage::fake("local");

        let openai_audio = ai::audio("Welcome to Laravel.")
            .female()
            .instructions("Speak warmly.")
            .await
            .unwrap();
        assert_eq!(openai_audio.provider, "openai");
        assert_eq!(openai_audio.mime_type, "audio/mpeg");
        assert_eq!(openai_audio.bytes(), b"FAKE-MP3-BYTES");
        let saved = openai_audio.store("clips").await.unwrap();
        assert!(saved.ends_with(".mp3"));
        assert_eq!(laravel::storage::get(&saved).await.unwrap().as_ref(), b"FAKE-MP3-BYTES");

        let gemini_audio = ai::audio("Hello Gemini.")
            .male()
            .instructions("Speak calmly.")
            .provider("gemini")
            .await
            .unwrap();
        assert_eq!(gemini_audio.provider, "gemini");
        assert_eq!(gemini_audio.mime_type, "audio/wav");
        assert_eq!(gemini_audio.bytes().len(), 48);
        assert_eq!(&gemini_audio.bytes()[0..4], b"RIFF");
        assert_eq!(&gemini_audio.bytes()[8..12], b"WAVE");
        assert_eq!(&gemini_audio.bytes()[44..48], &[1, 2, 3, 4]);

        let eleven_audio = ai::audio("Hello ElevenLabs.")
            .female()
            .provider("eleven")
            .provider_option("eleven", "output_format", json!("mp3_44100_128"))
            .provider_option("eleven", "voice_settings", json!({ "stability": 0.6 }))
            .await
            .unwrap();
        assert_eq!(eleven_audio.provider, "eleven");
        assert_eq!(eleven_audio.bytes(), b"ELEVEN-MP3");

        events_fake.assert_dispatched_times::<ai::events::GeneratingAudio>(3);
        events_fake.assert_dispatched_times::<ai::events::AudioGenerated>(3);
    })
    .await;
}

#[tokio::test]
async fn transcription_openai_gemini_eleven_and_failover() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "openai",
                laravel::config::ai::OpenAi::with_api_key("test-openai-key").base_url("https://openai.test/v1"),
            );
            ai_config.add_provider(
                "gemini",
                laravel::config::ai::Gemini::with_api_key("test-gemini-key").base_url("https://gemini.test/v1beta"),
            );
            ai_config.add_provider(
                "eleven",
                laravel::config::ai::ElevenLabs::with_api_key("test-eleven-key").base_url("https://eleven.test/v1"),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        let _http = client::fake()
            .with("https://openai.test/v1/audio/transcriptions", |req: &client::Request| {
                let data = req.data();
                assert!(req.has_file("file", "note.wav"));
                if data["model"] == "gpt-4o-transcribe-diarize" {
                    assert_eq!(data["response_format"], "diarized_json");
                    assert_eq!(data["chunking_strategy"], "auto");
                    client::response().json(json!({
                        "text": "Hi there. Hello!",
                        "segments": [
                            { "text": "Hi there.", "speaker": "A", "start": 0.0, "end": 1.2 },
                            { "text": "Hello!", "speaker": "B", "start": 1.3, "end": 2.1 }
                        ],
                        "usage": { "type": "duration", "seconds": 2.1 }
                    }))
                } else {
                    assert_eq!(data["model"], "gpt-transcribe");
                    assert_eq!(data["languages[]"], "en");
                    client::response().json(json!({
                        "text": "Hello from OpenAI",
                        "usage": { "type": "duration", "seconds": 3.5 }
                    }))
                }
            })
            .with("https://gemini.test/v1beta/interactions*", |req: &client::Request| {
                let body: Value = serde_json::from_slice(req.body()).unwrap();
                if body["model"] == "gemini-3.5-transcribe" {
                    assert_eq!(
                        body["generation_config"]["transcription_config"]["language_codes"],
                        json!(["en"])
                    );
                    assert_eq!(
                        body["generation_config"]["transcription_config"]["mode"]["diarization_mode"],
                        "speaker"
                    );
                    client::response().json(json!({
                        "steps": [{
                            "type": "model_output",
                            "content": [{
                                "type": "text",
                                "text": "Good morning team",
                                "annotations": [
                                    { "type": "word_info", "text": "Good", "speaker": "1", "start_offset": "0.1s", "end_offset": "0.4s" },
                                    { "type": "word_info", "text": "morning", "speaker": "1", "start_offset": "0.4s", "end_offset": "0.9s" },
                                    { "type": "word_info", "text": "team", "speaker": "2", "start_offset": "1.0s", "end_offset": "1.4s" }
                                ]
                            }]
                        }],
                        "usage": { "total_input_tokens": 40, "total_output_tokens": 12 }
                    }))
                } else {
                    assert_eq!(body["response_format"]["mime_type"], "application/json");
                    client::response().json(json!({
                        "steps": [{
                            "type": "model_output",
                            "content": [{
                                "type": "text",
                                "text": "{\"transcript\":\"Quick note\",\"segments\":[{\"text\":\"Quick note\",\"start_time\":\"01:02.5\",\"end_time\":\"01:05.0\"}]}"
                            }]
                        }],
                        "usage": { "total_input_tokens": 30, "total_output_tokens": 15 }
                    }))
                }
            })
            .with("https://eleven.test/v1/speech-to-text*", |req: &client::Request| {
                assert_eq!(req.header("xi-api-key"), Some("test-eleven-key"));
                let data = req.data();
                assert_eq!(data["model_id"], "scribe_v2");
                if data.get("source_url").is_some() {
                    client::response().json(json!({ "text": "From remote URL" }))
                } else {
                    assert_eq!(data["diarize"], "true");
                    assert!(req.has_file("file", "note.wav"));
                    client::response().json(json!({
                        "text": "One two three",
                        "words": [
                            { "type": "word", "text": "One", "speaker_id": "speaker_0", "start": 0.0, "end": 0.3 },
                            { "type": "spacing", "text": " " },
                            { "type": "word", "text": "two", "speaker_id": "speaker_0", "start": 0.35, "end": 0.6 },
                            { "type": "word", "text": "three", "speaker_id": "speaker_1", "start": 0.8, "end": 1.1 }
                        ]
                    }))
                }
            })
            .prevent_stray_requests();

        let events_fake = laravel::event::fake();
        let sample = ai::Attachment::from_bytes(b"RIFF....WAVE", "audio/wav").name("note.wav");

        // OpenAI default gpt-transcribe rejects `.diarize()` cleanly
        let err = ai::transcribe(sample.clone())
            .diarize()
            .provider("openai")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("diarization"), "unexpected error: {err}");

        let oai = ai::transcribe(sample.clone()).language("en").await.unwrap();
        assert_eq!(oai.text, "Hello from OpenAI");
        assert_eq!(oai.usage.audio_seconds, Some(3.5));

        let oai_diarized = ai::transcribe(sample.clone())
            .diarize()
            .model("gpt-4o-transcribe-diarize")
            .await
            .unwrap();
        assert_eq!(oai_diarized.segments.len(), 2);
        assert_eq!(oai_diarized.segments[0].speaker, "A");
        assert_eq!(oai_diarized.segments[1].text, "Hello!");

        // Gemini dedicated transcribe model groups consecutive word annotations by speaker
        let gem = ai::transcribe(sample.clone())
            .language("en")
            .diarize()
            .provider("gemini")
            .await
            .unwrap();
        assert_eq!(gem.text, "Good morning team");
        assert_eq!(gem.segments.len(), 2);
        assert_eq!(gem.segments[0].text, "Good morning");
        assert_eq!(gem.segments[0].speaker, "1");
        assert!((gem.segments[0].start_seconds - 0.1).abs() < 1e-6);
        assert!((gem.segments[0].end_seconds - 0.9).abs() < 1e-6);
        assert_eq!(gem.segments[1].text, "team");
        assert_eq!(gem.segments[1].speaker, "2");

        // Gemini general model parses MM:SS timestamps
        let gem_general = ai::transcribe(sample.clone())
            .diarize()
            .provider("gemini")
            .model("gemini-3.8-flash")
            .await
            .unwrap();
        assert_eq!(gem_general.text, "Quick note");
        assert_eq!(gem_general.segments.len(), 1);
        assert!((gem_general.segments[0].start_seconds - 62.5).abs() < 1e-6);
        assert!((gem_general.segments[0].end_seconds - 65.0).abs() < 1e-6);

        // ElevenLabs diarized multipart upload (word-level segments, skipping spacing tokens)
        let eleven = ai::transcribe(sample.clone())
            .diarize()
            .provider("eleven")
            .await
            .unwrap();
        assert_eq!(eleven.segments.len(), 3);
        assert_eq!(eleven.segments[0].text, "One");
        assert_eq!(eleven.segments[0].speaker, "speaker_0");
        assert_eq!(eleven.segments[1].text, "two");
        assert_eq!(eleven.segments[1].speaker, "speaker_0");
        assert_eq!(eleven.segments[2].text, "three");
        assert_eq!(eleven.segments[2].speaker, "speaker_1");

        // ElevenLabs remote URL
        let eleven_url = ai::transcribe(ai::Attachment::from_url(
            "https://cdn.example.com/clip.mp3",
            "audio/mpeg",
        ))
        .provider("eleven")
        .await
        .unwrap();
        assert_eq!(eleven_url.text, "From remote URL");

        events_fake.assert_dispatched_times::<ai::events::TranscriptionGenerated>(6);
        events_fake.assert_dispatched_times::<ai::events::TranscriptionFailed>(1);
    })
    .await;
}

#[tokio::test]
async fn stored_audio_and_transcription_uploads_use_the_media_extension() {
    let app = test_app();
    app.scope(async || {
        let _local = laravel::storage::fake("local");
        let http = client::fake()
            .with("https://openai.test/v1/audio/transcriptions", |_: &client::Request| {
                client::response().json(json!({ "text": "ok" }))
            })
            .prevent_stray_requests();

        for (mime, extension) in [
            ("audio/aac", "aac"),
            ("Audio/WebM;codecs=opus", "webm"),
            ("audio/unknown", "bin"),
        ] {
            let _audio = ai::fake_audio().reply_with_mime(b"speech", mime);
            let speech = ai::audio("Welcome.").await.unwrap();
            let path = speech.store("clips").await.unwrap();

            ai::transcribe(ai::Attachment::from_bytes(speech.bytes(), speech.mime_type()))
                .provider(OpenAi::with_api_key("test").base_url("https://openai.test/v1"))
                .await
                .unwrap();

            assert!(path.ends_with(&format!(".{extension}")), "stored {mime} as {path}");
            http.assert_sent(|req| req.files()[0].file_name() == format!("audio.{extension}"));
        }
    })
    .await;
}

#[tokio::test]
async fn transcription_strips_mime_parameters_for_filename_and_part_type() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider(
                "openai",
                laravel::config::ai::OpenAi::with_api_key("test-openai-key").base_url("https://openai.test/v1"),
            );
            ai_config.add_provider(
                "eleven",
                laravel::config::ai::ElevenLabs::with_api_key("test-eleven-key").base_url("https://eleven.test/v1"),
            );
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        let http = client::fake()
            .with(
                "https://openai.test/v1/audio/transcriptions",
                |_req: &client::Request| client::response().json(json!({ "text": "ok" })),
            )
            .with("https://eleven.test/v1/speech-to-text*", |_req: &client::Request| {
                client::response().json(json!({ "text": "ok" }))
            })
            .prevent_stray_requests();

        ai::transcribe(ai::Attachment::from_bytes(b"webm", "audio/webm;codecs=opus"))
            .provider("openai")
            .await
            .unwrap();
        ai::transcribe(ai::Attachment::from_bytes(b"mp4", "Audio/MP4; codecs=mp4a.40.2"))
            .provider("openai")
            .await
            .unwrap();
        ai::transcribe(ai::Attachment::from_bytes(b"webm", "audio/webm;codecs=opus"))
            .provider("eleven")
            .await
            .unwrap();

        let sent = http.recorded();
        let files: Vec<(&str, &str)> = sent
            .iter()
            .map(|(req, _)| {
                let file = &req.files()[0];
                (file.file_name(), file.content_type())
            })
            .collect();
        assert_eq!(
            files,
            vec![
                ("audio.webm", "audio/webm"),
                ("audio.m4a", "audio/mp4"),
                ("file.webm", "audio/webm"),
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn media_fakes_and_direct_uploaded_file_attachments_work_across_ai_sdk() {
    use laravel::http::{Json, UploadedFile};
    use laravel::routing::Router;
    use laravel::testing::MakesHttpRequests;
    use laravel::validation::{Valid, Validate};

    #[derive(serde::Deserialize, Validate)]
    #[validate(anyone)]
    struct MediaUploadForm {
        audio: UploadedFile,
        image: UploadedFile,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|router: &mut Router| {
                router.post("/upload-ai", |Valid(input): Valid<MediaUploadForm>| async move {
                    // Directly pass `&UploadedFile` to every AI SDK entry point without manual byte reading
                    let transcript = ai::transcribe(&input.audio).await?;
                    let emb = ai::embed(&input.image).await?;
                    let batch = ai::embeddings([&input.image]).await?;
                    let cls = ai::classify(&input.image).decide("Is this a PNG?").await?;
                    let img = ai::image("Stylize this").attach(&input.image).await?;
                    let reply = ai::prompt("Describe this").attach(&input.image).await?;
                    let spoken = ai::audio(&transcript.text).female().await?;

                    Ok::<_, laravel::Error>(Json(json!({
                        "transcript": transcript.text,
                        "embed_dims": emb.len(),
                        "batch_len": batch.len(),
                        "is_png": cls.is_true(),
                        "image_bytes": img.bytes().len(),
                        "reply": reply.output,
                        "audio_bytes": spoken.bytes().len(),
                    })))
                });
            });
        })
        .create();

    app.scope(async || {
        let images = ai::fake_images().reply(b"CUSTOM-PNG".to_vec());
        let audio = ai::fake_audio().reply(b"CUSTOM-MP3".to_vec());
        let transcriptions = ai::fake_transcriptions().reply("Uploaded speech");
        let embeddings = ai::fake_embeddings();
        let classifications = ai::fake_classification().reply(0.99);
        let prompts = ai::fake().reply::<ai::AnonymousAgent>("Looks like an image");

        let response = app
            .post("/api/upload-ai")
            .attach(
                "audio",
                client::Attachment::from_data(b"RIFF....WAVE".as_slice(), "clip.wav"),
            )
            .attach(
                "image",
                client::Attachment::from_data(b"\x89PNG\r\n\x1a\n".as_slice(), "photo.png"),
            )
            .await;
        response.assert_ok();

        let payload: Value = response.json();
        assert_eq!(payload["transcript"], "Uploaded speech");
        assert!(payload["embed_dims"].as_u64().unwrap() > 0);
        assert_eq!(payload["batch_len"], 1);
        assert_eq!(payload["is_png"], true);
        assert_eq!(payload["image_bytes"], 10);
        assert_eq!(payload["reply"], "Looks like an image");
        assert_eq!(payload["audio_bytes"], 10);

        images.assert_generated(|r| {
            r.prompt == "Stylize this"
                && r.attachments.len() == 1
                && r.attachments[0].filename.as_deref() == Some("photo.png")
                && matches!(r.attachments[0].source, ai::AttachmentSource::Base64 { .. })
        });
        audio.assert_generated(|r| r.text == "Uploaded speech" && r.voice == ai::Voice::Female);
        transcriptions.assert_generated(|r| {
            r.audio.filename.as_deref() == Some("clip.wav")
                && matches!(r.audio.source, ai::AttachmentSource::Base64 { .. })
        });
        embeddings.assert_generated_times(2);
        classifications.assert_classified_times(1);
        prompts.assert_prompted::<ai::AnonymousAgent>(|r| r.text == "Describe this");

        let strict_img = ai::fake_images().prevent_stray_images();
        strict_img.assert_nothing_generated();
        assert!(ai::image("unscripted").await.is_err());

        let strict_audio = ai::fake_audio().prevent_stray_audio();
        strict_audio.assert_nothing_generated();
        assert!(ai::audio("unscripted").await.is_err());

        let strict_tx = ai::fake_transcriptions().prevent_stray_transcriptions();
        strict_tx.assert_nothing_generated();
        assert!(
            ai::transcribe(ai::Attachment::from_bytes(b"123", "audio/mpeg"))
                .await
                .is_err()
        );
    })
    .await;
}

#[derive(Debug, PartialEq, Eq, ai::Choice)]
enum SupportDepartment {
    /// Payments, invoices, and refunds
    Billing,
    /// Lost, damaged, or delayed packages
    Shipping,
    /// Software crashes and errors
    Technical,
}

#[derive(Debug, ai::Classify)]
struct QuickTriage {
    /// Does this message convey urgency?
    is_urgent: bool,
    /// Which department should handle this?
    department: SupportDepartment,
}

#[tokio::test]
async fn chained_decide_and_collection_ergonomics() {
    #[derive(Debug, PartialEq, Eq)]
    struct DepartmentRecord {
        id: u64,
        name: &'static str,
        description: &'static str,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .create();

    app.scope(async || {
        use laravel::prelude::*;

        // 1. String .decide(...) with shorthand fake replies (bool, f64, reply_with)
        let fake = ai::fake_classification()
            .reply(true)
            .reply(false)
            .reply(0.75)
            .reply(0.75)
            .reply(0.92);

        assert!("Win free crypto now!".decide("Is this spam?").await.unwrap());
        assert!(
            !String::from("Order #42 arrived safely")
                .decide("Is this spam?")
                .await
                .unwrap()
        );
        // Threshold defaults to 0.5 and can be raised with .threshold(...)
        assert!("Maybe spam".decide("Is this spam?").threshold(0.7).await.unwrap());
        assert!(!"Maybe spam".decide("Is this spam?").threshold(0.8).await.unwrap());
        // .if_true/.if_false + .answer() exposes full BooleanAnswer & usage
        let detailed = "Refund requested"
            .decide("Is this a refund request?")
            .if_true("Asks for money back")
            .if_false("General inquiry")
            .answer()
            .await
            .unwrap();
        assert!(detailed.is_true_above(0.9));
        assert!((detailed.probability - 0.92).abs() < 1e-9);
        assert!(detailed.usage.input_tokens > 0);
        fake.assert_classified(|req| {
            matches!(
                req.question("answer"),
                Some(ai::Question::Boolean {
                    true_description: Some(t),
                    false_description: Some(f),
                    ..
                }) if t == "Asks for money back" && f == "General inquiry"
            )
        });
        drop(fake);

        // 2. Attachment .decide(...)
        let att_fake = ai::fake_classification().reply(true);
        let receipt = ai::Attachment::from_bytes(b"%PDF-1.4...", "application/pdf").name("receipt.pdf");
        assert!(receipt.decide("Is this a receipt?").await.unwrap());
        att_fake.assert_classified(|req| req.input.attachments().len() == 1);
        drop(att_fake);

        // 3. Slice / array / Vec .decide(question, input)
        let slice_fake = ai::fake_classification()
            .reply("shipping")
            .reply(String::from("billing"))
            .reply(("technical", 0.91))
            .reply(("billing", 0.40))
            .reply(("billing", 0.85))
            .reply("technical");

        let chosen: &str = ["billing", "shipping", "technical"]
            .decide("Which team?", "My box arrived crushed")
            .await
            .unwrap();
        assert_eq!(chosen, "shipping");

        let owned_teams = Vec::from([String::from("billing"), String::from("sales")]);
        let owned_choice: String = owned_teams
            .decide("Which team?", "Double charged on my invoice")
            .await
            .unwrap();
        assert_eq!(owned_choice, "billing");

        let described_choice: &str = [
            ("billing", "Invoices and refunds"),
            ("technical", "App crashes and bugs"),
        ]
        .decide("Which team?", "The app crashes on checkout")
        .await
        .unwrap();
        assert_eq!(described_choice, "technical");

        // .threshold(...) flips slice decision output to Option<...>
        let low_confidence: Option<&str> = ["billing", "shipping"]
            .decide("Which team?", "Hello there")
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(low_confidence, None);

        let high_confidence: Option<&str> = ["billing", "shipping"]
            .decide("Which team?", "Charge error")
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(high_confidence, Some("billing"));

        // .answer() on slice decision returns full ChoiceAnswer
        let full_slice = ["billing", "technical"]
            .decide("Which team?", "500 error")
            .answer()
            .await
            .unwrap();
        assert_eq!(full_slice.choice, "technical");

        // Fewer than 2 items fails gracefully
        assert!(["only-one"].decide("Pick?", "input").await.is_err());

        slice_fake.assert_classified(|req| {
            matches!(
                req.question("answer"),
                Some(ai::Question::Choice { options, .. })
                    if options.len() == 2
                        && options[1].key == "technical"
                        && options[1].description.as_deref() == Some("App crashes and bugs")
            )
        });
        drop(slice_fake);

        // 4. Models / custom structs via .by(...) and .describe(...)
        let departments = Vec::from([
            DepartmentRecord {
                id: 1,
                name: "billing",
                description: "Invoices and refunds",
            },
            DepartmentRecord {
                id: 2,
                name: "shipping",
                description: "Packages and carriers",
            },
        ]);

        let model_fake = ai::fake_classification()
            .reply("shipping")
            .reply(("shipping", 0.35))
            .reply(("billing", 0.90));

        let picked: &DepartmentRecord = departments
            .decide("Which department?", "Package never arrived")
            .by(|d| d.name)
            .describe(|d| d.description)
            .await
            .unwrap();
        assert_eq!(picked.id, 2);

        let uncertain: Option<&DepartmentRecord> = departments
            .decide("Which department?", "Not sure")
            .by(|d| d.name)
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(uncertain, None);

        let confident: Option<&DepartmentRecord> = departments
            .decide("Which department?", "Refund invoice #9")
            .by(|d| d.name)
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(confident.map(|d| d.id), Some(1));

        model_fake.assert_classified(|req| {
            matches!(
                req.question("answer"),
                Some(ai::Question::Choice { options, .. })
                    if options.len() == 2
                        && options[0].description.as_deref() == Some("Invoices and refunds")
            )
        });
        drop(model_fake);

        // 5. Choice enum: Enum::decide(...), slice of enum variants, and enum fake replies
        let enum_fake = ai::fake_classification()
            .reply(SupportDepartment::Shipping)
            .reply((SupportDepartment::Billing, 0.45))
            .reply((SupportDepartment::Technical, 0.95))
            .reply(SupportDepartment::Billing)
            .reply(SupportDepartment::Technical);

        let team = SupportDepartment::decide("Which team?", "Box arrived open")
            .await
            .unwrap();
        assert_eq!(team, SupportDepartment::Shipping);

        let maybe_team = SupportDepartment::decide("Which team?", "Ambiguous")
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(maybe_team, None);

        let sure_team = SupportDepartment::decide("Which team?", "Crash on login")
            .threshold(0.8)
            .await
            .unwrap();
        assert_eq!(sure_team, Some(SupportDepartment::Technical));

        let enum_answer = SupportDepartment::decide("Which team?", "Invoice")
            .answer()
            .await
            .unwrap();
        assert_eq!(enum_answer.choice, SupportDepartment::Billing);

        // Subset of enum variants in a slice carries their doc descriptions automatically
        let subset_team: SupportDepartment = [SupportDepartment::Billing, SupportDepartment::Technical]
            .decide("Which team?", "Crash on checkout")
            .await
            .unwrap();
        assert_eq!(subset_team, SupportDepartment::Technical);

        enum_fake.assert_classified(|req| {
            matches!(
                req.question("answer"),
                Some(ai::Question::Choice { options, .. })
                    if options.len() == 2
                        && options[0].key == "billing"
                        && options[0].description.as_deref() == Some("Payments, invoices, and refunds")
                        && options[1].key == "technical"
            )
        });
        drop(enum_fake);

        // 6. Classify::classify associated helper
        let triage_fake = ai::fake_classification().reply(
            ai::ClassificationReply::new()
                .boolean("is_urgent", 0.95)
                .choice("department", "shipping", 0.9),
        );
        let triage = QuickTriage::classify("My box is missing!").await.unwrap();
        assert!(triage.is_urgent);
        assert_eq!(triage.department, SupportDepartment::Shipping);
        drop(triage_fake);

        // 7. Dynamic reply_with returning plain bool or &str directly
        let dyn_fake = ai::fake_classification().reply_with(|req| req.contains("crypto"));
        assert!("Free crypto!".decide("Is this spam?").await.unwrap());
        assert!(!"Hello friend".decide("Is this spam?").await.unwrap());
        drop(dyn_fake);

        let dyn_choice =
            ai::fake_classification().reply_with(|req| if req.contains("refund") { "billing" } else { "technical" });
        assert_eq!(
            ["billing", "technical"]
                .decide("Team?", "I need a refund")
                .await
                .unwrap(),
            "billing"
        );
        assert_eq!(
            ["billing", "technical"].decide("Team?", "App crashed").await.unwrap(),
            "technical"
        );
        drop(dyn_choice);
    })
    .await;
}

#[tokio::test]
async fn chained_to_media_and_embedding_shortcuts() {
    use laravel::http::UploadedFile;
    use laravel::prelude::*;

    #[laravel::input]
    #[validate(anyone)]
    struct ShortcutUploadForm {
        audio: UploadedFile,
        image: UploadedFile,
    }

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_routing(|routing, _| {
            routing.api(|router: &mut Router| {
                router.post("/chained-ai", |Valid(input): Valid<ShortcutUploadForm>| async move {
                    let transcript = input.audio.to_transcription().language("en").await?;
                    let is_photo = input.image.decide("Is this a photo?").await?;
                    let img_vec = input.image.to_embedding().await?;
                    let txt_vec = transcript.text.to_embedding().await?;
                    let batch = ["first", "second"].to_embeddings().await?;
                    let media_batch = [&input.image].to_embeddings().await?;
                    let art = "A lighthouse at dusk".to_image().landscape().await?;
                    let clip = transcript.text.to_audio().female().await?;

                    Ok::<_, laravel::Error>(Json(json!({
                        "transcript": transcript.text,
                        "is_photo": is_photo,
                        "img_vec_len": img_vec.len(),
                        "txt_vec_len": txt_vec.len(),
                        "batch_len": batch.len(),
                        "media_batch_len": media_batch.len(),
                        "art_bytes": art.bytes().len(),
                        "clip_bytes": clip.bytes().len(),
                    })))
                });
            });
        })
        .create();

    app.scope(async || {
        let images = ai::fake_images().reply(b"CHAINED-IMG".to_vec());
        let audio = ai::fake_audio().reply(b"CHAINED-MP3".to_vec());
        let transcriptions = ai::fake_transcriptions().reply("Hello chained world");
        let embeddings = ai::fake_embeddings();
        let classifications = ai::fake_classification().reply(true);

        let response = app
            .post("/api/chained-ai")
            .attach(
                "audio",
                client::Attachment::from_data(b"RIFF....WAVE".as_slice(), "voice.wav"),
            )
            .attach(
                "image",
                client::Attachment::from_data(b"\x89PNG\r\n\x1a\n".as_slice(), "pic.png"),
            )
            .await;
        response.assert_ok();

        let payload: Value = response.json();
        assert_eq!(payload["transcript"], "Hello chained world");
        assert_eq!(payload["is_photo"], true);
        assert!(payload["img_vec_len"].as_u64().unwrap() > 0);
        assert!(payload["txt_vec_len"].as_u64().unwrap() > 0);
        assert_eq!(payload["batch_len"], 2);
        assert_eq!(payload["media_batch_len"], 1);
        assert_eq!(payload["art_bytes"], 11);
        assert_eq!(payload["clip_bytes"], 11);

        // Attachment shortcuts also work outside handlers
        let att_audio = ai::Attachment::from_bytes(b"ID3...", "audio/mpeg");
        let att_tx = att_audio.to_transcription().await.unwrap();
        assert!(!att_tx.text.is_empty());
        let att_emb = att_audio.to_embedding().await.unwrap();
        assert!(!att_emb.is_empty());

        images.assert_generated(|r| r.prompt == "A lighthouse at dusk" && r.size == Some(ai::ImageSize::Landscape));
        audio.assert_generated(|r| r.text == "Hello chained world" && r.voice == ai::Voice::Female);
        transcriptions.assert_generated_times(2);
        embeddings.assert_generated_times(5);
        classifications.assert_classified_times(1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live OPENAI_API_KEY"]
async fn media_live_openai_audio_transcription_and_image() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("set OPENAI_API_KEY");
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider("openai", laravel::config::ai::OpenAi::with_api_key(api_key));
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // 1. TTS -> generate real MP3 audio
        let speech = ai::audio("Hello from Laravel for Rust.")
            .female()
            .provider("openai")
            .await
            .expect("OpenAI TTS failed");
        assert!(!speech.bytes().is_empty());
        assert_eq!(speech.mime_type, "audio/mpeg");

        // 2. STT -> transcribe that generated MP3 back to text (default + diarized)
        let attachment = ai::Attachment::from_bytes(speech.bytes(), &speech.mime_type).name("speech.mp3");
        let transcript = ai::transcribe(attachment.clone())
            .language("en")
            .provider("openai")
            .await
            .expect("OpenAI transcription failed");
        let lower = transcript.text.to_ascii_lowercase();
        assert!(
            lower.contains("laravel") && lower.contains("rust"),
            "unexpected OpenAI transcript: {:?}",
            transcript.text
        );

        let diarized = ai::transcribe(attachment)
            .diarize()
            .provider("openai")
            .model("gpt-4o-transcribe-diarize")
            .await
            .expect("OpenAI diarized transcription failed");
        assert!(!diarized.text.is_empty());
        assert!(!diarized.segments.is_empty(), "expected diarized segments from OpenAI");

        // 3. Image generation + image editing with attachment
        let image = ai::image("A minimalist red geometric cube on a plain white background")
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("openai")
            .await
            .expect("OpenAI image generation failed");
        assert!(!image.bytes().is_empty());
        assert!(image.mime_type().starts_with("image/"));

        let edited = ai::image("Change the cube color to green")
            .attach(ai::Attachment::from_bytes(image.bytes(), image.mime_type()).name("cube.png"))
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("openai")
            .await
            .expect("OpenAI image edit failed");
        assert!(!edited.bytes().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live GEMINI_API_KEY"]
async fn media_live_gemini_audio_transcription_and_image() {
    let api_key = std::env::var("GEMINI_API_KEY").expect("set GEMINI_API_KEY");
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider("gemini", laravel::config::ai::Gemini::with_api_key(api_key));
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // 1. TTS -> generate real WAV audio (PCM wrapped into RIFF/WAVE)
        let speech = ai::audio("The quick brown fox jumps over the lazy dog.")
            .female()
            .provider("gemini")
            .await
            .expect("Gemini TTS failed");
        assert!(speech.bytes().len() > 44);
        assert_eq!(&speech.bytes()[0..4], b"RIFF");
        assert_eq!(&speech.bytes()[8..12], b"WAVE");
        assert_eq!(speech.mime_type, "audio/wav");

        // 2. STT -> transcribe that WAV back to text (default + diarized)
        let attachment = ai::Attachment::from_bytes(speech.bytes(), &speech.mime_type).name("speech.wav");
        let transcript = ai::transcribe(attachment.clone())
            .language("en")
            .provider("gemini")
            .await
            .expect("Gemini transcription failed");
        let lower = transcript.text.to_ascii_lowercase();
        assert!(
            lower.contains("fox") && lower.contains("dog"),
            "unexpected Gemini transcript: {:?}",
            transcript.text
        );

        let diarized = ai::transcribe(attachment)
            .language("en")
            .diarize()
            .provider("gemini")
            .await
            .expect("Gemini diarized transcription failed");
        assert!(!diarized.text.is_empty());
        assert!(!diarized.segments.is_empty(), "expected diarized segments from Gemini");

        // 3. Image generation + image editing with attachment
        let image = ai::image("A minimalist blue geometric sphere on a plain white background")
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("gemini")
            .await
            .expect("Gemini image generation failed");
        assert!(!image.bytes().is_empty());
        assert!(image.mime_type().starts_with("image/"));

        let edited = ai::image("Turn the sphere into a golden pyramid")
            .attach(ai::Attachment::from_bytes(image.bytes(), image.mime_type()).name("sphere.png"))
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("gemini")
            .await
            .expect("Gemini image edit failed");
        assert!(!edited.bytes().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live ELEVENLABS_API_KEY"]
async fn media_live_elevenlabs_audio_and_transcription() {
    use laravel::prelude::*;

    let api_key = std::env::var("ELEVENLABS_API_KEY").expect("set ELEVENLABS_API_KEY");
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider("eleven", laravel::config::ai::ElevenLabs::with_api_key(api_key));
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // 1. TTS -> female voice (default) with query + body provider options
        let speech = "Hello from Laravel for Rust on ElevenLabs."
            .to_audio()
            .female()
            .provider("eleven")
            .provider_option("eleven", "output_format", json!("mp3_44100_128"))
            .provider_option(
                "eleven",
                "voice_settings",
                json!({ "stability": 0.5, "similarity_boost": 0.75 }),
            )
            .await
            .expect("ElevenLabs female TTS failed");
        assert!(
            speech.bytes().len() > 1000,
            "ElevenLabs MP3 unexpectedly small: {}",
            speech.bytes().len()
        );
        assert_eq!(speech.mime_type, "audio/mpeg");

        // 2. TTS -> male voice
        let male_speech = "Testing male voice synthesis."
            .to_audio()
            .male()
            .provider("eleven")
            .await
            .expect("ElevenLabs male TTS failed");
        assert!(male_speech.bytes().len() > 500);
        assert_eq!(male_speech.mime_type, "audio/mpeg");

        // 3. STT -> transcribe synthesized MP3 back to text (default + diarized)
        let attachment = ai::Attachment::from_bytes(speech.bytes(), &speech.mime_type).name("speech.mp3");
        let transcript = attachment
            .to_transcription()
            .language("en")
            .provider("eleven")
            .await
            .expect("ElevenLabs transcription failed");
        let lower = transcript.text.to_ascii_lowercase();
        assert!(
            lower.contains("laravel") && lower.contains("rust"),
            "unexpected ElevenLabs transcript: {:?}",
            transcript.text
        );

        let diarized = attachment
            .to_transcription()
            .language("en")
            .diarize()
            .provider("eleven")
            .await
            .expect("ElevenLabs diarized transcription failed");
        assert!(!diarized.text.is_empty());
        assert!(
            !diarized.segments.is_empty(),
            "expected diarized segments from ElevenLabs, got empty (text={:?})",
            diarized.text
        );
        assert!(
            diarized.segments.iter().any(|s| !s.speaker.is_empty()),
            "expected speaker labels in ElevenLabs segments: {:?}",
            &diarized.segments[..diarized.segments.len().min(3)]
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live XAI_API_KEY"]
async fn media_live_xai_text_and_image() {
    use futures_util::StreamExt;
    use laravel::prelude::*;

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, ai::Schema)]
    struct CitySummary {
        /// Official city name
        city: String,
        /// Two-letter ISO country code
        country_code: String,
    }

    #[ai::tool]
    /// Multiply two integers and return the exact product.
    async fn xai_multiply(
        /// First factor
        a: i64,
        /// Second factor
        b: i64,
    ) -> i64 {
        a * b
    }

    let api_key = std::env::var("XAI_API_KEY").expect("set XAI_API_KEY");
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |cfg, _| {
            let mut ai_config = laravel::config::ai::Ai::default();
            ai_config.add_provider("xai", laravel::config::ai::Xai::with_api_key(api_key));
            cfg.set(ai_config);
        })
        .create();

    app.scope(async || {
        // 1. Default model text prompt
        let reply = ai::prompt("Reply with the single word: PONG")
            .provider("xai")
            .await
            .expect("xAI default model prompt failed");
        assert!(
            reply.output.to_ascii_uppercase().contains("PONG"),
            "unexpected xAI reply: {:?}",
            reply.output
        );
        assert!(reply.usage.input_tokens > 0 && reply.usage.output_tokens > 0);

        // 2. Cheapest model + streaming
        let mut stream = ai::prompt("Count from 1 to 3 separated by commas.")
            .provider("xai")
            .model(ai::Model::Cheapest)
            .stream();
        let mut collected = String::new();
        while let Some(event) = stream.next().await {
            if let ai::Event::TextDelta { delta, .. } = event.expect("xAI stream event error") {
                collected.push_str(&delta);
            }
        }
        assert!(
            collected.contains('1') && collected.contains('3'),
            "unexpected xAI stream: {collected:?}"
        );

        // 3. Tool calling
        let tool_reply = ai::agent("Use xai_multiply for arithmetic and reply with only the number.")
            .provider("xai")
            .model(ai::Model::Cheapest)
            .tool(xai_multiply::tool())
            .prompt("What is 17 * 23?")
            .await
            .expect("xAI tool call failed");
        assert!(
            tool_reply.output.contains("391"),
            "expected 391 from xAI tool call, got {:?}",
            tool_reply.output
        );

        // 4. Structured output
        let structured = ai::agent("Return the requested JSON fields.")
            .provider("xai")
            .model(ai::Model::Cheapest)
            .output::<CitySummary>()
            .prompt("Summarize Tokyo, Japan.")
            .await
            .expect("xAI structured output failed");
        assert_eq!(structured.output.country_code.to_ascii_uppercase(), "JP");

        // 5. Image generation
        let image = "A minimalist emerald green cube on a plain white background"
            .to_image()
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("xai")
            .await
            .expect("xAI image generation failed");
        assert!(
            image.bytes().len() > 1000,
            "xAI image unexpectedly small: {}",
            image.bytes().len()
        );
        let header = &image.bytes()[..image.bytes().len().min(8)];
        let is_jpeg = header.starts_with(&[0xFF, 0xD8, 0xFF]);
        let is_png = header.starts_with(b"\x89PNG\r\n\x1a\n");
        let is_webp = header.starts_with(b"RIFF");
        assert!(
            is_jpeg || is_png || is_webp,
            "unexpected xAI image magic bytes: {header:02x?}, mime={}",
            image.mime_type()
        );
        if is_png {
            assert_eq!(
                image.mime_type(),
                "image/png",
                "xAI returned PNG bytes but mime_type was {}",
                image.mime_type()
            );
        } else if is_jpeg {
            assert_eq!(
                image.mime_type(),
                "image/jpeg",
                "xAI returned JPEG bytes but mime_type was {}",
                image.mime_type()
            );
        } else if is_webp {
            assert_eq!(
                image.mime_type(),
                "image/webp",
                "xAI returned WebP bytes but mime_type was {}",
                image.mime_type()
            );
        }

        // 6. Image editing via /v1/images/edits
        let edited = "Change the cube color to bright crimson red"
            .to_image()
            .attach(ai::Attachment::from_bytes(image.bytes(), image.mime_type()).name("cube.jpg"))
            .square()
            .quality(ai::ImageQuality::Low)
            .provider("xai")
            .await
            .expect("xAI image edit failed");
        assert!(edited.bytes().len() > 1000);
        assert!(edited.mime_type().starts_with("image/"));
    })
    .await;
}

#[tokio::test]
async fn anthropic_and_openai_sampling_tool_choice_none_citations_and_cloud_422() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut ai_cfg = Ai::default();
            ai_cfg.add_provider(
                "anthropic",
                Anthropic {
                    api_key: Some("sk-ant-test".into()),
                    base_url: "https://api.anthropic.test/v1".into(),
                    ..Default::default()
                },
            );
            ai_cfg.add_provider(
                "openai",
                OpenAi {
                    api_key: Some("sk-openai-test".into()),
                    base_url: "https://api.openai.test/v1".into(),
                    ..Default::default()
                },
            );
            ai_cfg.add_provider(
                "laravel-cloud",
                LaravelCloud::default()
                    .api_key("lc-test")
                    .url("https://gateway.laravel.test"),
            );
            config.set(ai_cfg);
        })
        .create();

    app.scope(async || {
        let anthropic_json = json!({
            "id": "msg_dedup",
            "model": "claude-sonnet-5-5",
            "content": [{
                "type": "text",
                "text": "Grounded answer",
                "citations": [
                    { "type": "web_search_result_location", "url": "https://laravel.com/docs", "title": "Docs" },
                    { "type": "web_search_result_location", "url": "https://laravel.com/docs", "title": "Docs" },
                    { "type": "web_search_result_location", "url": "https://rust-lang.org", "title": "Rust" }
                ]
            }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        });
        let anthropic_sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sse\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"url\":\"https://laravel.com/docs\",\"title\":\"Docs\"}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"url\":\"https://laravel.com/docs\",\"title\":\"Docs\"}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let openai_json = json!({
            "id": "resp_1",
            "model": "gpt-6-luna",
            "status": "completed",
            "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "ok" }] }],
            "usage": { "input_tokens": 5, "output_tokens": 2 }
        });

        let http_fake = client::fake()
            .with(
                "https://api.anthropic.test/v1/messages",
                client::sequence()
                    .push(client::response().json(&anthropic_json))
                    .push(client::response().body(anthropic_sse)),
            )
            .with(
                "https://api.openai.test/v1/responses",
                client::response().json(&openai_json),
            )
            .prevent_stray_requests();

        /// Dummy tool for testing `ToolChoice::None`.
        #[ai::tool]
        async fn noop_tool() -> Result<String> {
            Ok("ok".into())
        }

        // 1. Anthropic: omits temperature/top_p on Claude 5.x, omits tools/tool_choice on ToolChoice::None
        //    without prior tool history, and deduplicates citations in both sync and streaming modes.
        let res = ai::prompt("Answer without tools")
            .provider("anthropic")
            .model("claude-sonnet-5-5")
            .temperature(0.2)
            .top_p(0.9)
            .tools(ai::tools![noop_tool])
            .tool_choice(ai::ToolChoice::None)
            .await
            .expect("anthropic sync failed");
        assert_eq!(res.citations.len(), 2);
        assert_eq!(res.citations[0].url, "https://laravel.com/docs");
        assert_eq!(res.citations[1].url, "https://rust-lang.org");

        let mut stream = ai::prompt("Stream citations")
            .provider("anthropic")
            .model("claude-sonnet-5-5")
            .stream();
        let mut streamed_citations = 0;
        while let Some(ev) = stream.next().await {
            if matches!(ev.expect("stream event"), ai::Event::Citation(_)) {
                streamed_citations += 1;
            }
        }
        assert_eq!(streamed_citations, 1);

        // 2. OpenAI: omits temperature/top_p on gpt-6* models.
        ai::prompt("Hello")
            .provider("openai")
            .model("gpt-6-luna")
            .temperature(0.3)
            .top_p(0.8)
            .await
            .expect("openai sync failed");

        let recorded = http_fake.recorded();
        let ant_body: Value = serde_json::from_slice(recorded[0].0.body()).unwrap();
        assert!(ant_body.get("temperature").is_none(), "Claude 5.x must omit temperature: {ant_body}");
        assert!(ant_body.get("top_p").is_none(), "Claude 5.x must omit top_p: {ant_body}");
        assert!(ant_body.get("tools").is_none(), "ToolChoice::None without tool history must omit tools: {ant_body}");
        assert!(ant_body.get("tool_choice").is_none(), "ToolChoice::None without tool history must omit tool_choice: {ant_body}");

        let oai_body: Value = serde_json::from_slice(recorded[2].0.body()).unwrap();
        assert!(oai_body.get("temperature").is_none(), "gpt-6 must omit temperature: {oai_body}");
        assert!(oai_body.get("top_p").is_none(), "gpt-6 must omit top_p: {oai_body}");

        // 3. Laravel Cloud rejects remote URL attachments with typed 422 UnsupportedAttachment.
        let err = ai::prompt("Describe")
            .provider("laravel-cloud")
            .attach(ai::Attachment::from_url("https://example.com/a.png", "image/png"))
            .await
            .expect_err("expected 422 UnsupportedAttachment");
        assert!(err.is::<ai::UnsupportedAttachment>(), "unexpected error: {err:?}");
        assert_eq!(err.status(), http::StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
async fn conversation_helper_starts_or_resumes_in_one_call() {
    use laravel::config::database::ConnectionConfig;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        let _fake = ai::fake()
            .reply::<AnonymousAgent>("First")
            .reply::<AnonymousAgent>("Second");

        let first = ai::prompt("Hi")
            .conversation(None::<ai::ConversationId>, ("users", 42))
            .await
            .expect("first turn");
        let conv_id = first.conversation_id.clone().expect("conversation id");

        let second = ai::prompt("Again")
            .conversation(Some(&conv_id), ("users", 42))
            .await
            .expect("second turn");
        assert_eq!(second.conversation_id.as_ref(), Some(&conv_id));
    })
    .await;
}

#[tokio::test]
async fn openai_compatible_keeps_numeric_content() {
    test_app()
        .scope(async || {
            let sse_body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"The price is $\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":125}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\".\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let _http = client::fake()
                .with(
                    "https://numeric.llm.test/v1/chat/completions",
                    client::sequence()
                        .push(
                            client::response()
                                .header("content-type", "text/event-stream")
                                .body(sse_body),
                        )
                        .push(client::response().json(json!({
                            "choices": [{ "message": { "role": "assistant", "content": 125 }, "finish_reason": "stop" }],
                        }))),
                )
                .prevent_stray_requests();
            let provider = || OpenAiCompatible::new("https://numeric.llm.test/v1").default_model("llama-3.3");

            let mut stream = ai::prompt("What is the price?").provider(provider()).stream();
            let mut streamed_text = String::new();
            let mut finished_text = None;
            while let Some(event) = stream.next().await {
                match event.unwrap() {
                    Event::TextDelta { delta, .. } => streamed_text.push_str(&delta),
                    Event::Finished(response) => finished_text = Some(response.text),
                    _ => {}
                }
            }
            assert_eq!(streamed_text, "The price is $125.");
            assert_eq!(finished_text.as_deref(), Some("The price is $125."));

            let response = ai::prompt("What is the price?").provider(provider()).await.unwrap();
            assert_eq!(response.text, "125");
        })
        .await;
}

#[test]
fn config_reports_which_modalities_each_provider_supports() {
    use Modality::{Audio, Classification, Embeddings, Image, Text, Transcription};

    let mut ai = Ai::default();
    ai.add_provider("custom", ProviderConfig::custom("in-house"));
    ai.add_provider("media", ProviderConfig::failover(["openai", "gemini"]));
    ai.add_provider("mixed", ProviderConfig::failover(["openai", "anthropic"]));

    let supported = |name: &str| {
        [Text, Image, Audio, Transcription, Embeddings, Classification]
            .into_iter()
            .filter(|modality| ai.supports(name, *modality))
            .collect::<Vec<_>>()
    };

    assert_eq!(supported("anthropic"), [Text]);
    assert_eq!(supported("openai"), [Text, Image, Audio, Transcription, Embeddings]);
    assert_eq!(
        supported("gemini"),
        [Text, Image, Audio, Transcription, Embeddings, Classification]
    );
    assert_eq!(supported("laravel-cloud"), [Text, Embeddings, Classification]);
    assert_eq!(supported("xai"), [Text, Image]);
    assert_eq!(supported("eleven"), [Audio, Transcription]);
    assert_eq!(supported("typesafe"), [Classification]);
    assert_eq!(supported("ollama"), [Text, Image, Audio, Transcription, Embeddings]);
    assert_eq!(supported("custom"), [Text]);
    assert_eq!(supported("media"), [Text, Image, Audio, Transcription]);
    assert_eq!(supported("mixed"), [Text]);
    assert_eq!(supported("missing"), []);
}

#[tokio::test]
async fn a_step_that_ends_while_its_tools_run_leaves_no_unanswered_calls() {
    use laravel::config::database::ConnectionConfig;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        /// Check how many of a product are in stock.
        #[ai::tool]
        async fn check_stock(ctx: ToolContext, product: String) -> Result<String> {
            ctx.progress(format!("Checking {product}..."));
            std::future::pending().await
        }

        let _fake = ai::fake()
            .reply::<AnonymousAgent>("Hello!")
            .script::<AnonymousAgent>([Reply::call("check_stock", json!({ "product": "lamp" }))])
            .script::<AnonymousAgent>([Reply::call("missing_tool", json!({}))])
            .reply::<AnonymousAgent>("Sure.");

        let first = ai::prompt("Hi").for_user(("users", 1)).await.unwrap();
        let conversation = first.conversation_id.unwrap();

        // The user stops the answer while the tool runs...
        let mut stream = ai::prompt("Is the lamp in stock?")
            .conversation(Some(&conversation), ("users", 1))
            .tool(check_stock::tool())
            .stream();
        while let Some(event) = stream.next().await {
            if matches!(event.unwrap(), Event::ToolResult { preliminary: true, .. }) {
                break;
            }
        }
        drop(stream);

        // The model calls a tool the agent doesn't have...
        let error = ai::prompt("Is the mug in stock?")
            .conversation(Some(&conversation), ("users", 1))
            .await
            .unwrap_err();
        assert!(error.is::<ai::NoSuchTool>());

        let next = ai::prompt("Never mind.")
            .conversation(Some(&conversation), ("users", 1))
            .await
            .unwrap();
        assert_eq!(next.messages.iter().flat_map(Message::tool_calls).count(), 0);
        assert_eq!(
            next.messages.iter().map(Message::text).collect::<Vec<_>>(),
            [
                "Hi",
                "Hello!",
                "Is the lamp in stock?",
                "Is the mug in stock?",
                "Never mind.",
                "Sure."
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn anthropic_thinking_and_sampling_follow_the_model_version_and_reasoning_effort() {
    use ReasoningEffort as Effort;

    let app = test_app();

    app.scope(async || {
        let http_fake = client::fake()
            .with(
                "https://sampling.anthropic.test/v1/messages",
                anthropic_reply("end_turn", &json!([{ "type": "text", "text": "ok" }])),
            )
            .prevent_stray_requests();

        let budget = json!({ "type": "enabled", "budget_tokens": 10240 });
        let disabled = json!({ "type": "disabled" });
        let adaptive = json!({ "type": "adaptive" });
        for (model, effort, thinking, sampling) in [
            ("claude-sonnet-4-20250514", Effort::High, &budget, false),
            ("anthropic/claude-sonnet-4.5", Effort::High, &budget, false),
            ("claude-haiku-4-5-20251001", Effort::ProviderDefault, &Value::Null, true),
            ("claude-sonnet-4-6", Effort::None, &disabled, true),
            ("claude-sonnet-4-6", Effort::High, &adaptive, false),
            ("claude-opus-4-7", Effort::None, &disabled, false),
            ("claude-opus-4-8", Effort::None, &disabled, false),
            (
                "us.anthropic.claude-opus-5-6-v1:0",
                Effort::ProviderDefault,
                &Value::Null,
                false,
            ),
        ] {
            ai::prompt("Classify this ticket.")
                .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://sampling.anthropic.test/v1"))
                .model(model)
                .reasoning(effort)
                .temperature(0.0)
                .top_p(0.5)
                .await
                .unwrap();

            let body: Value = serde_json::from_slice(http_fake.sent().last().unwrap().body()).unwrap();
            assert_eq!(&body["thinking"], thinking, "{model}");
            assert_eq!(body.get("temperature"), sampling.then_some(&json!(0.0)), "{model}");
            assert_eq!(body.get("top_p"), sampling.then_some(&json!(0.5)), "{model}");
        }
    })
    .await;
}

#[tokio::test]
async fn filtered_out_step_tools_are_not_executed() {
    struct DropRefund;

    impl ai::Middleware for DropRefund {
        async fn handle(&self, step: PendingStep, next: ai::Next) -> Result<StepResult> {
            next.run(step.without_tools(["refund_order"])).await
        }
    }

    let app = test_app();
    app.scope(async || {
        let refund_calls = Arc::new(AtomicUsize::new(0));
        let make_tools = |require_approval: bool| {
            let calls = Arc::clone(&refund_calls);
            let lookup = Tool::dynamic(
                "lookup_order",
                "Look up an order.",
                json!({ "type": "object", "properties": { "id": { "type": "integer" } } }),
                |_ctx, _args| async move { Ok(ToolOutput::Text("Order #42".into())) },
            );
            let refund = Tool::dynamic(
                "refund_order",
                "Refund an order.",
                json!({ "type": "object", "properties": { "id": { "type": "integer" } } }),
                move |_ctx, _args| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(ToolOutput::Text("Refunded".into()))
                    }
                },
            );
            let refund = if require_approval {
                refund.require_approval("Confirm refund")
            } else {
                refund
            };
            Tools::new().with(lookup).with(refund)
        };

        // 1. `prepare_step` with `only_tools` rejects calls to excluded tools, even if they require approval...
        let _fake = ai::fake().script::<AnonymousAgent>([Reply::call("refund_order", json!({ "id": 42 }))]);
        let error = ai::agent("Support agent.")
            .tools(make_tools(true))
            .prepare_step(|step| async move { Ok(step.only_tools(["lookup_order"])) })
            .prompt("Where is order #42?")
            .await
            .unwrap_err();
        assert!(error.is::<ai::NoSuchTool>());
        assert_eq!(refund_calls.load(Ordering::SeqCst), 0);

        // 2. `repair_unknown_tools` treats excluded tools as unavailable and feeds back only active tools...
        let _fake = ai::fake().script::<AnonymousAgent>([
            Reply::call("refund_order", json!({ "id": 42 })),
            Reply::text("Cannot refund on this step."),
        ]);
        let response = ai::agent("Support agent.")
            .tools(make_tools(false))
            .prepare_step(|step| async move { Ok(step.only_tools(["lookup_order"])) })
            .prompt("Where is order #42?")
            .repair_unknown_tools(true)
            .await
            .unwrap();
        assert_eq!(response.output, "Cannot refund on this step.");
        assert_eq!(refund_calls.load(Ordering::SeqCst), 0);
        let first_result = &response.steps[0].tool_results[0];
        assert!(first_result.failed);
        assert!(first_result.output.as_text().contains("Available tools: lookup_order."));

        // 3. Step middleware narrowing tools also blocks execution of removed tools...
        let _fake = ai::fake().script::<AnonymousAgent>([Reply::call("refund_order", json!({ "id": 42 }))]);
        let error = ai::agent("Support agent.")
            .tools(make_tools(false))
            .middleware(ai::middleware![DropRefund])
            .prompt("Where is order #42?")
            .await
            .unwrap_err();
        assert!(error.is::<ai::NoSuchTool>());
        assert_eq!(refund_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[cfg(feature = "database-sqlite")]
#[tokio::test]
async fn prune_conversations_handles_more_expired_rows_than_sql_variable_limit() {
    use laravel::config::database::ConnectionConfig;
    use laravel::time::ToSpan;

    const EXPIRED: u64 = 32_767;

    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.set(Ai::default());
            config.database.default = "primary".into();
            let mut conn = ConnectionConfig::new("sqlite::memory:");
            conn.max_connections = 1;
            config.database.connections.insert("primary".into(), conn);
        })
        .create();

    app.scope(async || {
        mod ai_tables_migration {
            laravel::ai::tables!();
        }

        laravel::db::transaction(async |tx| ai_tables_migration::migrate(tx).await)
            .await
            .unwrap();

        let now = laravel::now().timestamp();
        let old = now - jiff::SignedDuration::from_hours(40 * 24);

        // Insert 32,767 expired conversations (exceeding SQLite's 32,766 bind limit) plus one recent conversation.
        let expired = EXPIRED as i64;
        laravel::db::query!(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < {expired}) \
             INSERT INTO agent_conversations (id, participant_type, participant_id, title, created_at, updated_at) \
             SELECT printf('expired-%05d', n), 'users', '1', 'Old', {old}, {old} FROM seq"
        )
        .statement()
        .await
        .unwrap();

        laravel::db::table("agent_conversations")
            .insert(laravel::db::values! {
                id: "recent-1",
                participant_type: "users",
                participant_id: "1",
                title: "Recent",
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        laravel::db::query!(
            "INSERT INTO agent_conversation_messages (conversation_id, agent, role, status, content, payload, created_at) \
             VALUES ('expired-00001', 'bot', 'user', 'completed', 'hi', '{{}}', {old}), \
                    ('expired-32767', 'bot', 'user', 'completed', 'hi', '{{}}', {old}), \
                    ('recent-1', 'bot', 'user', 'completed', 'hi', '{{}}', {now})"
        )
        .statement()
        .await
        .unwrap();

        let deleted = ai::prune_conversations(30.days()).await.unwrap();
        assert_eq!(deleted, EXPIRED);

        assert_eq!(laravel::db::table("agent_conversations").count().await.unwrap(), 1);
        assert_eq!(
            laravel::db::table("agent_conversation_messages").count().await.unwrap(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn multimodal_tool_output_sends_resolved_attachments_across_providers() {
    test_app()
        .scope(async || {
            let png = b"\x89PNG\r\n\x1a\nfake";
            let png_b64 = "iVBORw0KGgpmYWtl";
            let _disk = laravel::storage::fake("local");
            laravel::storage::put("returns/42.png", png.as_slice()).await.unwrap();

            let view_photo = || {
                Tool::dynamic("view_photo", "Show a return photo.", json!({ "type": "object" }), |_ctx, args| async move {
                    let path = args["path"].as_str().unwrap_or("returns/42.png");
                    Ok(ToolOutput::content(vec![
                        ai::ContentPart::Text {
                            text: "Photo for return #42".into(),
                        },
                        ai::ContentPart::Attachment(ai::Attachment::from_storage(path)),
                    ]))
                })
            };

            let http = client::fake()
                .with(
                    "https://mm-anthropic.test/v1/messages",
                    client::sequence()
                        .push(client::response().json(json!({
                            "id": "msg_1",
                            "model": "claude-sonnet-5",
                            "stop_reason": "tool_use",
                            "content": [{ "type": "tool_use", "id": "toolu_1", "name": "view_photo", "input": {} }],
                            "usage": { "input_tokens": 5, "output_tokens": 5 }
                        })))
                        .push(client::response().json(json!({
                            "id": "msg_2",
                            "model": "claude-sonnet-5",
                            "stop_reason": "end_turn",
                            "content": [{ "type": "text", "text": "Looks damaged." }],
                            "usage": { "input_tokens": 10, "output_tokens": 4 }
                        })))
                        .push(client::response().json(json!({
                            "id": "msg_3",
                            "model": "claude-sonnet-5",
                            "stop_reason": "tool_use",
                            "content": [{ "type": "tool_use", "id": "toolu_2", "name": "view_photo", "input": { "path": "returns/missing.png" } }],
                            "usage": { "input_tokens": 5, "output_tokens": 5 }
                        }))),
                )
                .with(
                    "https://mm-openai.test/v1/responses",
                    client::sequence()
                        .push(client::response().json(json!({
                            "id": "resp_1",
                            "model": "gpt-5",
                            "status": "completed",
                            "output": [{ "type": "function_call", "call_id": "call_oai", "name": "view_photo", "arguments": "{}" }],
                            "usage": { "input_tokens": 5, "output_tokens": 5 }
                        })))
                        .push(client::response().json(json!({
                            "id": "resp_2",
                            "model": "gpt-5",
                            "status": "completed",
                            "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Looks damaged." }] }],
                            "usage": { "input_tokens": 10, "output_tokens": 4 }
                        }))),
                )
                .with(
                    "https://mm-gemini.test/v1beta/interactions",
                    client::sequence()
                        .push(client::response().json(json!({
                            "id": "int_1",
                            "status": "completed",
                            "steps": [{ "type": "function_call", "id": "call_gem", "name": "view_photo", "arguments": {} }],
                            "usage": { "total_input_tokens": 5, "total_output_tokens": 5 }
                        })))
                        .push(client::response().json(json!({
                            "id": "int_2",
                            "status": "completed",
                            "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "Looks damaged." }] }],
                            "usage": { "total_input_tokens": 10, "total_output_tokens": 4 }
                        }))),
                )
                .with(
                    "https://mm-compat.test/v1/chat/completions",
                    client::sequence()
                        .push(client::response().json(json!({
                            "id": "chatcmpl-1",
                            "model": "llama-3.3",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [{ "id": "call_compat", "type": "function", "function": { "name": "view_photo", "arguments": "{}" } }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": { "prompt_tokens": 5, "completion_tokens": 5 }
                        })))
                        .push(client::response().json(json!({
                            "id": "chatcmpl-2",
                            "model": "llama-3.3",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "Looks damaged." },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 4 }
                        }))),
                )
                .prevent_stray_requests();

            // Anthropic
            let ant = ai::prompt("Inspect return #42")
                .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://mm-anthropic.test/v1"))
                .tool(view_photo())
                .await
                .unwrap();
            assert_eq!(ant.output, "Looks damaged.");

            // OpenAI Responses
            let oai = ai::prompt("Inspect return #42")
                .provider(OpenAi::with_api_key("sk-oai-test").base_url("https://mm-openai.test/v1"))
                .tool(view_photo())
                .await
                .unwrap();
            assert_eq!(oai.output, "Looks damaged.");

            // Gemini Interactions
            let gem = ai::prompt("Inspect return #42")
                .provider(Gemini::with_api_key("gem-key").base_url("https://mm-gemini.test/v1beta"))
                .tool(view_photo())
                .await
                .unwrap();
            assert_eq!(gem.output, "Looks damaged.");

            // OpenAI-compatible Chat Completions
            let compat = ai::prompt("Inspect return #42")
                .provider(OpenAiCompatible::new("https://mm-compat.test/v1").default_model("llama-3.3"))
                .tool(view_photo())
                .await
                .unwrap();
            assert_eq!(compat.output, "Looks damaged.");

            // Missing storage path inside ToolOutput::Content surfaces an error instead of silently dropping it.
            let missing_err = ai::prompt("Inspect missing return")
                .provider(Anthropic::with_api_key("sk-ant-test").base_url("https://mm-anthropic.test/v1"))
                .tool(view_photo())
                .await
                .unwrap_err();
            assert!(
                missing_err.to_string().contains("returns/missing.png"),
                "expected missing storage path error, got: {missing_err}"
            );

            let sent = http.sent();
            let body = |index: usize| serde_json::from_slice::<Value>(sent[index].body()).unwrap();

            // Anthropic step 2: tool_result.content is a block array with text + base64 image.
            let ant_step2 = body(1);
            let ant_result = &ant_step2["messages"][2]["content"][0];
            assert_eq!(ant_result["type"], "tool_result");
            assert_eq!(
                ant_result["content"],
                json!([
                    { "type": "text", "text": "Photo for return #42" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": png_b64 } }
                ])
            );

            // OpenAI step 2: function_call_output.output is a content array with input_text + input_image.
            let oai_step2 = body(3);
            let oai_result = &oai_step2["input"][0];
            assert_eq!(oai_result["type"], "function_call_output");
            assert_eq!(
                oai_result["output"],
                json!([
                    { "type": "input_text", "text": "Photo for return #42" },
                    { "type": "input_image", "image_url": format!("data:image/png;base64,{png_b64}") }
                ])
            );

            // Gemini step 2: function_result.result has text + image blocks.
            let gem_step2 = body(5);
            let gem_result = gem_step2["input"].as_array().unwrap().last().unwrap();
            assert_eq!(gem_result["type"], "function_result");
            assert_eq!(
                gem_result["result"],
                json!([
                    { "type": "text", "text": "Photo for return #42" },
                    { "type": "image", "mime_type": "image/png", "data": png_b64 }
                ])
            );

            // OpenAI-compatible step 2: text in role:tool followed by image_url in role:user.
            let compat_step2 = body(7);
            let compat_msgs = compat_step2["messages"].as_array().unwrap();
            assert_eq!(compat_msgs[2]["role"], "tool");
            assert_eq!(compat_msgs[2]["content"], "Photo for return #42");
            assert_eq!(
                compat_msgs[3],
                json!({
                    "role": "user",
                    "content": [{ "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{png_b64}") } }]
                })
            );
        })
        .await;
}

#[tokio::test]
async fn system_messages_are_sent_by_anthropic_openai_and_gemini() {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .create();

    app.scope(async || {
        let anthropic_response = json!({
            "id": "msg_1",
            "model": "claude-sonnet-5-5",
            "content": [{ "type": "text", "text": "Oui." }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        });
        let openai_response = json!({
            "id": "resp_1",
            "model": "gpt-6-luna",
            "status": "completed",
            "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Oui." }] }],
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        });
        let gemini_response = json!({
            "id": "inter_1",
            "status": "completed",
            "outputs": [{ "type": "text", "text": "Oui." }],
            "usage": { "total_input_tokens": 1, "total_output_tokens": 1 }
        });

        let http = client::fake()
            .with(
                "https://api.anthropic.com/v1/messages",
                client::response().json(&anthropic_response),
            )
            .with(
                "https://api.openai.com/v1/responses",
                client::response().json(&openai_response),
            )
            .with(
                "https://generativelanguage.googleapis.com/v1beta/interactions",
                client::response().json(&gemini_response),
            )
            .prevent_stray_requests();

        ai::prompt("Hi")
            .messages(vec![Message::system("Always answer in French.")])
            .provider(Anthropic::with_api_key("sk-ant-test"))
            .await
            .unwrap();

        ai::agent("Be concise.")
            .cache_instructions(true)
            .prompt("Hi")
            .messages(vec![Message::system("Always answer in French.")])
            .provider(Anthropic::with_api_key("sk-ant-test"))
            .await
            .unwrap();

        ai::agent("Be concise.")
            .prompt("Hi")
            .messages(vec![Message::system("Always answer in French.")])
            .provider(OpenAi::with_api_key("sk-openai-test"))
            .await
            .unwrap();

        ai::agent("Be concise.")
            .prompt("Hi")
            .messages(vec![Message::system("Always answer in French.")])
            .provider(Gemini::with_api_key("gem-test-key"))
            .await
            .unwrap();

        let bodies: Vec<Value> = http
            .sent()
            .into_iter()
            .map(|request| serde_json::from_slice(request.body()).unwrap())
            .collect();

        assert_eq!(bodies[0]["system"], json!("Always answer in French."));
        assert_eq!(
            bodies[1]["system"],
            json!([{
                "type": "text",
                "text": "Be concise.\n\nAlways answer in French.",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(
            bodies[2]["instructions"],
            json!("Be concise.\n\nAlways answer in French.")
        );
        assert_eq!(
            bodies[3]["system_instruction"],
            json!("Be concise.\n\nAlways answer in French.")
        );
    })
    .await;
}
