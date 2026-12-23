//! Provider observations, deliberately separate from deterministic Runtime guards.
use super::*;
use rig::completion::{Message, ToolDefinition};
use rig::message::ToolName;
use serde_json::json;
use std::sync::Arc;

const OPTIONAL_CASES: &[&str] = &["image_add", "image_remove", "image_position"];
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jL1kAAAAASUVORK5CYII=";

const CASES: &[&str] = &[
    "identical",
    "short_prompt",
    "system_start",
    "system_middle",
    "system_tail",
    "user_tail",
    "history_append",
    "history_edit",
    "history_reorder",
    "compaction",
    "tool_add",
    "tool_remove",
    "tool_order",
    "tool_description",
    "tool_schema",
    "output_budget",
    "size_8",
    "size_16",
    "size_32",
    "size_64",
    "size_128",
    "user_metadata",
    "tool_result",
];

fn archive(run: &str, records: usize) -> String {
    let mut text = format!("Synthetic cache matrix {run}\n");
    for index in 0..records {
        text.push_str(&format!("Record {index:04}: the archive contains a blue square, a green circle, and a red triangle. Preserve this record as reference context.\n"));
    }
    text
}

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition::new(
        ToolName::new(name).unwrap(),
        "Synthetic read-only lookup",
        json!({
            "type": "object", "properties": {"key": {"type": "string"}},
            "required": ["key"], "additionalProperties": false,
        }),
    )
}

fn requests(case: &str, run: &str) -> (CompletionRequest, CompletionRequest) {
    let records = case
        .strip_prefix("size_")
        .map(|size| size.parse().unwrap())
        .unwrap_or(if case == "short_prompt" { 1 } else { 512 });
    let system = archive(run, records);
    let baseline = CompletionRequest::new("Reply only CACHE_PROBE_OK. Do not call tools.")
        .preamble(system.clone())
        .messages([
            Message::user("Remember marker ALPHA."),
            Message::assistant("ALPHA recorded."),
        ])
        .tools(vec![tool("lookup_alpha"), tool("lookup_beta")])
        .max_tokens(256);
    let mut variant = baseline.clone();
    match case {
        "identical" | "short_prompt" | "size_8" | "size_16" | "size_32" | "size_64" | "size_128" => {}
        "system_start" => variant.chat_history[0] = Message::system(format!("Changed policy.\n{system}")).into(),
        "system_middle" => variant.chat_history[0] = Message::system(system.replacen("Record 0256:", "Changed 0256:", 1)).into(),
        "system_tail" => variant.chat_history[0] = Message::system(format!("{system}Tail context changed.")).into(),
        "user_tail" => *variant.chat_history.last_mut().unwrap() = Message::user("Reply only CACHE_PROBE_OK. This is a new turn. Do not call tools.").into(),
        "history_append" => variant = variant.messages([Message::user("Remember marker BETA."), Message::assistant("BETA recorded.")]),
        "history_edit" => variant.chat_history[1] = Message::user("Remember marker GAMMA.").into(),
        "history_reorder" => {
            // Preserve valid user/assistant alternation while changing history order.
            let pair = [Message::user("Remember marker BETA."), Message::assistant("BETA recorded.")];
            let baseline = baseline.messages(pair.clone());
            variant = baseline.clone();
            variant.chat_history[1..5].rotate_left(2);
            return (baseline, variant);
        }
        "compaction" => variant.chat_history.splice(1..3, [Message::user("Summary: marker ALPHA is recorded.").into()]).for_each(drop),
        "tool_add" => variant.tools.push(tool("lookup_gamma").into()),
        "tool_remove" => { variant.tools.pop(); }
        "tool_order" => variant.tools.reverse(),
        "tool_description" => Arc::make_mut(&mut variant.tools[0]).description.push_str(" Return the exact record."),
        "tool_schema" => Arc::make_mut(&mut variant.tools[0]).parameters["properties"]["key"]["description"] = json!("An exact archive key"),
        "output_budget" => variant.max_tokens = Some(128),
        "user_metadata" => *variant.chat_history.last_mut().unwrap() = Message::user("<openagent-message-metadata>local_date=2030-01-02 utc_offset=+08:00</openagent-message-metadata>\nReply only CACHE_PROBE_OK. Do not call tools.").into(),
        "tool_result" => {
            let name = ToolName::new("lookup_alpha").unwrap();
            let call = rig::message::AssistantContent::tool_call("cache-call", name.clone(), json!({"key": "ALPHA"}));
            let rig::message::AssistantContent::ToolCall(call) = &call else { unreachable!() };
            let baseline = baseline.messages([
                Message::from(rig::message::AssistantContent::ToolCall(call.clone())),
                Message::tool_result(call.id.clone(), name.clone(), "ALPHA found"),
            ]);
            variant = baseline.clone();
            let last = variant.chat_history.len() - 2;
            variant.chat_history[last] = Message::tool_result(call.id.clone(), name, "ALPHA changed").into();
            return (baseline, variant);
        }
        "image_add" | "image_remove" | "image_position" => {
            let image = rig::message::UserContent::image_base64(PNG, Some(rig::message::ImageMediaType::PNG), None);
            let text = rig::message::UserContent::text("Reply only CACHE_PROBE_OK. Do not call tools.");
            *variant.chat_history.last_mut().unwrap() = Message::from(vec![image, text]).into();
            if case == "image_remove" { return (variant, baseline); }
            if case == "image_position" {
                let baseline = variant.clone();
                if let Message::User { content } = Arc::make_mut(variant.chat_history.last_mut().unwrap()) { content.reverse(); }
                return (baseline, variant);
            }
        }
        _ => panic!("unknown cache scenario"),
    }
    (baseline, variant)
}

async fn observe(
    model: &rig::DynModel<rig::operation::Completion>,
    request: CompletionRequest,
    case: &str,
    phase: &str,
) -> Result<Usage, String> {
    let start = Instant::now();
    let usage = tokio::time::timeout(Duration::from_secs(180), async {
        let stream = model
            .stream(request)
            .map_err(|_| "provider request failed".to_string())?;
        let response = stream
            .finish()
            .await
            .map_err(|_| "provider stream failed (details omitted)".to_string())?;
        Ok::<_, String>(response.usage)
    })
    .await
    .map_err(|_| "provider request timed out".to_string())??;
    let input = measured_input(usage)?;
    println!("[cache-matrix] scenario={case} phase={phase} input_tokens={input} cached_tokens={} written_tokens={} hit_rate={:.2}% elapsed_ms={}",
        usage.cached_input_tokens.unwrap_or(0), usage.cache_creation_input_tokens.unwrap_or(0),
        100.0 * usage.cached_input_tokens.unwrap_or(0) as f64 / input as f64, start.elapsed().as_millis());
    Ok(usage)
}

async fn matrix(
    model: rig::DynModel<rig::operation::Completion>,
    cases: &[&str],
) -> Result<(), String> {
    let delay = std::env::var("OPENAGENT_TEST_CACHE_DELAY_SECONDS")
        .unwrap_or_else(|_| "0".into())
        .parse::<u64>()
        .ok()
        .filter(|value| *value <= 7_200)
        .ok_or("OPENAGENT_TEST_CACHE_DELAY_SECONDS must be 0 through 7200")?;
    let parallel = std::env::var("OPENAGENT_TEST_CACHE_PARALLEL")
        .unwrap_or_else(|_| "3".into())
        .parse::<usize>()
        .ok()
        .filter(|value| (1..=8).contains(value))
        .ok_or("OPENAGENT_TEST_CACHE_PARALLEL must be 1 through 8")?;
    let run = uuid::Uuid::new_v4().to_string();
    let mut failures = Vec::new();
    for case in cases {
        // Separate scenario content with a nonce. Shared tool prefixes may
        // already be cached, so the anchor is never assumed to be cold.
        let (baseline, variant) = requests(case, &format!("{run}/{case}"));
        let mut observed = Vec::new();
        for (phase, request) in [
            ("baseline", baseline.clone()),
            ("changed", variant.clone()),
            ("repeat_changed", variant),
            ("restore_original", baseline),
        ] {
            if *case == "identical" && phase == "restore_original" {
                // Real concurrency observes routing/visibility; no synthetic hit counter.
                let outcomes = futures::future::join_all(
                    (0..parallel)
                        .map(|_| observe(&model, request.clone(), case, "concurrent_repeat")),
                )
                .await;
                for outcome in outcomes {
                    if let Err(error) = outcome {
                        failures.push(format!("{case}/concurrent_repeat: {error}"));
                    }
                }
                if delay > 0 {
                    println!(
                        "[cache-matrix] scenario=identical phase=retention_wait seconds={delay}"
                    );
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
            }
            match observe(&model, request, case, phase).await {
                Ok(usage) => observed.push(usage),
                Err(error) => {
                    failures.push(format!("{case}/{phase}: {error}"));
                    break;
                }
            }
        }
        if observed.len() == 4 {
            // Changed and recovery requests are observations, not identical-request samples.
            println!("[cache-matrix] scenario={case} status=measured");
            if *case == "identical" && warm_hit_rate(&observed)? == 0.0 {
                failures.push("identical: no provider cache reads observed".into());
            }
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    println!(
        "[cache-matrix] status=passed measured_scenarios={}",
        cases.len()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "opt-in real-provider cache mutation matrix; 95 requests by default"]
async fn real_model_cache_hit_rate_matrix() -> Result<(), String> {
    let selected =
        std::env::var("OPENAGENT_TEST_CACHE_SCENARIOS").unwrap_or_else(|_| CASES.join(","));
    let cases = selected_cases(&selected)?;
    let agent_config = local_test_model_config()?.agent_config();
    with_active_completion_model!(&agent_config, None::<crate::RuntimeEventEmitter>, |model| {
        matrix(model, &cases).await
    })
}

fn selected_cases(selected: &str) -> Result<Vec<&str>, String> {
    let cases: Vec<_> = selected.split(',').map(str::trim).collect();
    if cases.is_empty()
        || cases
            .iter()
            .any(|case| !CASES.contains(case) && !OPTIONAL_CASES.contains(case))
    {
        return Err(format!(
            "OPENAGENT_TEST_CACHE_SCENARIOS must select comma-separated names from {}",
            CASES
                .iter()
                .chain(OPTIONAL_CASES)
                .copied()
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if !cases.contains(&"identical") {
        return Err("cache matrix must include the identical capability control".into());
    }
    if cases
        .iter()
        .enumerate()
        .any(|(index, case)| cases[..index].contains(case))
    {
        return Err(
            "cache matrix scenarios must be unique to avoid reusing an already warmed anchor"
                .into(),
        );
    }
    Ok(cases)
}

#[test]
fn cache_matrix_rejects_ambiguous_or_uncontrolled_selections_before_model_calls() {
    for invalid in [
        "",
        "identical,",
        "system_tail",
        "identical,unknown",
        "identical,identical",
    ] {
        assert!(selected_cases(invalid).is_err(), "selection={invalid}");
    }
    assert_eq!(
        selected_cases(" identical, image_add ").unwrap(),
        ["identical", "image_add"]
    );
    assert_eq!(selected_cases(&CASES.join(",")).unwrap().len(), CASES.len());
}

#[test]
fn cache_matrix_exercises_distinct_valid_request_boundaries() {
    for case in CASES.iter().chain(OPTIONAL_CASES) {
        let (baseline, variant) = requests(case, "fixture");
        baseline.validate_message_content().unwrap();
        variant.validate_message_content().unwrap();
        assert_eq!(
            serde_json::to_value(&baseline).unwrap() == serde_json::to_value(&variant).unwrap(),
            matches!(*case, "identical" | "short_prompt") || case.starts_with("size_"),
            "scenario={case}"
        );
    }
}

#[test]
fn cache_matrix_covers_all_supported_test_provider_wires() {
    let openai = rig::providers::openai::OpenAIConfig::new("fixture-key").client();
    let mut anthropic = rig::providers::anthropic::AnthropicConfig::new("fixture-key")
        .client()
        .completion("claude-sonnet-4-20250514");
    anthropic.wire = anthropic.wire.with_prompt_caching();
    for case in CASES.iter().chain(OPTIONAL_CASES) {
        let (baseline, variant) = requests(case, "wire-fixture");
        for request in [baseline, variant] {
            crate::model_fixture::encoded_body(&openai.responses("gpt-4.1").wire, request.clone());
            crate::model_fixture::encoded_body(&openai.chat("gpt-4.1").wire, request.clone());
            crate::model_fixture::encoded_body(&anthropic.wire, request);
        }
    }
}
