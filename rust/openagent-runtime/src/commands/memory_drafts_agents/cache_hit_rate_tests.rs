use super::local_test_model_tests::local_test_model_config;
use crate::checkpoint::input_context_tokens;
use rig::completion::{CompletionRequest, Usage};
use std::time::{Duration, Instant};

fn measured_input(usage: Usage) -> Result<u64, String> {
    let input = input_context_tokens(usage);
    let cached =
        usage.cached_input_tokens.unwrap_or(0) + usage.cache_creation_input_tokens.unwrap_or(0);
    if input == 0 {
        return Err("provider did not report input usage".into());
    }
    if usage.total_tokens.is_some_and(|total| total < input)
        || usage
            .total_tokens
            .zip(usage.output_tokens)
            .is_some_and(|(total, output)| total != input + output)
        || cached > input
    {
        return Err("provider cache counters do not reconcile with input usage".into());
    }
    Ok(input)
}

fn warm_hit_rate(usages: &[Usage]) -> Result<f64, String> {
    if usages.len() < 2 {
        return Err("cache measurement needs a baseline and a repeated request".into());
    }
    let mut input = 0;
    let mut cached = 0;
    for usage in &usages[1..] {
        input += measured_input(*usage)?;
        cached += usage.cached_input_tokens.unwrap_or(0);
    }
    Ok(cached as f64 / input as f64)
}

async fn repeat_requests(
    model: rig::DynModel<rig::operation::Completion>,
    requests: usize,
) -> Result<Vec<Usage>, String> {
    // A unique prefix avoids inheriting another run's warm cache. Within this
    // run every request is identical, with no appended completion/history.
    let mut prompt = format!("Synthetic cache probe {}\n", uuid::Uuid::new_v4());
    for index in 0..512 {
        prompt.push_str(&format!(
            "Record {index:04}: the archive contains a blue square, a green circle, and a red triangle. Preserve this record as reference context.\n"
        ));
    }
    prompt.push_str("Reply only CACHE_PROBE_OK. Do not summarize the archive or call tools.");
    let request = CompletionRequest::new(prompt).max_tokens(256);
    let mut usages = Vec::with_capacity(requests);
    for index in 0..requests {
        let start = Instant::now();
        let usage = tokio::time::timeout(Duration::from_secs(180), async {
            let stream = model
                .stream(request.clone())
                .map_err(|_| "provider request failed".to_string())?;
            let response = stream.finish().await.map_err(|_| {
                "provider streaming request failed (details omitted to protect credentials)"
                    .to_string()
            })?;
            Ok::<_, String>(response.usage)
        })
        .await
        .map_err(|_| "provider request timed out after 180 seconds".to_string())??;
        let input = measured_input(usage)?;
        println!(
            "[cache-hit-rate] request={} phase={} input_tokens={} cached_tokens={} written_tokens={} output_tokens={} hit_rate={:.2}% elapsed_ms={}",
            index + 1,
            if index == 0 { "baseline" } else { "repeat" },
            input,
            usage.cached_input_tokens.unwrap_or(0),
            usage.cache_creation_input_tokens.unwrap_or(0),
            usage.output_tokens.unwrap_or(0),
            100.0 * usage.cached_input_tokens.unwrap_or(0) as f64 / input as f64,
            start.elapsed().as_millis(),
        );
        usages.push(usage);
    }
    Ok(usages)
}

#[tokio::test]
#[ignore = "opt-in real-provider cache measurement; requires model credentials"]
async fn real_model_cache_hit_rate() -> Result<(), String> {
    let requests = std::env::var("OPENAGENT_TEST_CACHE_REQUESTS")
        .unwrap_or_else(|_| "3".into())
        .parse::<usize>()
        .ok()
        .filter(|count| (2..=10).contains(count))
        .ok_or("OPENAGENT_TEST_CACHE_REQUESTS must be an integer from 2 to 10")?;
    let agent_config = local_test_model_config()?.agent_config();
    let usages = with_active_completion_model!(
        &agent_config,
        None::<crate::RuntimeEventEmitter>,
        |model| { repeat_requests(model, requests).await }
    )?;
    let rate = warm_hit_rate(&usages)?;
    println!(
        "[cache-hit-rate] repeated_requests={} weighted_hit_rate={:.2}%",
        requests - 1,
        rate * 100.0,
    );
    if rate == 0.0 {
        return Err("no cache reads observed on repeated requests; provider may report misses or omit cache metrics; cache capability was not verified".into());
    }
    Ok(())
}

#[test]
fn cache_measurement_weights_repeated_input_and_excludes_baseline() {
    let usages = [
        Usage::new().input_tokens(Some(500)).total_tokens(Some(500)),
        Usage::new()
            .input_tokens(Some(100))
            .total_tokens(Some(110))
            .output_tokens(Some(10))
            .cached_input_tokens(Some(80)),
        Usage::new()
            .input_tokens(Some(900))
            .total_tokens(Some(910))
            .output_tokens(Some(10))
            .cached_input_tokens(Some(600))
            .cache_creation_input_tokens(Some(200)),
    ];
    assert!((warm_hit_rate(&usages).unwrap() - 0.68).abs() < f64::EPSILON);
}

#[test]
fn cache_measurement_distinguishes_missing_invalid_and_zero_usage() {
    assert!(measured_input(Usage::new()).is_err());
    assert!(measured_input(
        Usage::new()
            .input_tokens(Some(100))
            .total_tokens(Some(90))
            .cached_input_tokens(Some(80))
    )
    .is_err());
    assert!(measured_input(
        Usage::new()
            .input_tokens(Some(100))
            .total_tokens(Some(100))
            .cached_input_tokens(Some(101))
    )
    .is_err());
    assert!(measured_input(
        Usage::new()
            .cached_input_tokens(Some(120))
            .cache_creation_input_tokens(Some(30))
    )
    .is_err());
    let miss = Usage::new().input_tokens(Some(100)).total_tokens(Some(100));
    assert_eq!(warm_hit_rate(&[miss, miss]).unwrap(), 0.0);
    assert!(warm_hit_rate(&[miss]).is_err());
}
