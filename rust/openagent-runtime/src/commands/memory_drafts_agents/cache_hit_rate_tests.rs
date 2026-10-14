use super::local_test_model_tests::local_test_model_config;
use crate::checkpoint::input_context_tokens;
use crate::commands::providers::{
    make_anthropic_completion_model, make_openai_completions_client, make_openai_responses_client,
};
use futures::StreamExt;
use rig::completion::{CompletionModel, Usage};
use std::time::{Duration, Instant};

fn measured_input(usage: Usage) -> Result<u64, String> {
    let input = input_context_tokens(usage);
    let separate =
        usage.input_tokens + usage.cached_input_tokens + usage.cache_creation_input_tokens;
    let reported = usage.total_tokens.saturating_sub(usage.output_tokens);
    if input == 0 {
        return Err("provider did not report input usage".into());
    }
    if (reported > 0 && reported != usage.input_tokens && reported != separate)
        || usage.cached_input_tokens + usage.cache_creation_input_tokens > input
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
        cached += usage.cached_input_tokens;
    }
    Ok(cached as f64 / input as f64)
}

async fn repeat_requests<M: CompletionModel>(
    model: M,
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
    let request = model.completion_request(prompt).max_tokens(256).build();
    let mut usages = Vec::with_capacity(requests);
    for index in 0..requests {
        let start = Instant::now();
        let usage = tokio::time::timeout(Duration::from_secs(180), async {
            let mut stream = model.stream(request.clone()).await.map_err(|_| {
                "provider streaming request failed (details omitted to protect credentials)"
                    .to_string()
            })?;
            while let Some(chunk) = stream.next().await {
                chunk.map_err(|_| "provider stream failed".to_string())?;
            }
            Ok::<_, String>(stream.usage())
        })
        .await
        .map_err(|_| "provider request timed out after 180 seconds".to_string())??;
        let input = measured_input(usage)?;
        println!(
            "[cache-hit-rate] request={} phase={} input_tokens={} cached_tokens={} written_tokens={} output_tokens={} hit_rate={:.2}% elapsed_ms={}",
            index + 1,
            if index == 0 { "baseline" } else { "repeat" },
            input,
            usage.cached_input_tokens,
            usage.cache_creation_input_tokens,
            usage.output_tokens,
            100.0 * usage.cached_input_tokens as f64 / input as f64,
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
        Usage {
            input_tokens: 500,
            total_tokens: 500,
            ..Usage::new()
        },
        Usage {
            input_tokens: 100,
            total_tokens: 110,
            output_tokens: 10,
            cached_input_tokens: 80,
            ..Usage::new()
        },
        Usage {
            input_tokens: 100,
            total_tokens: 910,
            output_tokens: 10,
            cached_input_tokens: 600,
            cache_creation_input_tokens: 200,
            ..Usage::new()
        },
    ];
    assert!((warm_hit_rate(&usages).unwrap() - 0.68).abs() < f64::EPSILON);
}

#[test]
fn cache_measurement_distinguishes_missing_invalid_and_zero_usage() {
    assert!(measured_input(Usage::new()).is_err());
    assert!(measured_input(Usage {
        input_tokens: 100,
        total_tokens: 90,
        cached_input_tokens: 80,
        ..Usage::new()
    })
    .is_err());
    assert!(measured_input(Usage {
        input_tokens: 100,
        total_tokens: 100,
        cached_input_tokens: 101,
        ..Usage::new()
    })
    .is_err());
    assert_eq!(
        measured_input(Usage {
            cached_input_tokens: 120,
            cache_creation_input_tokens: 30,
            ..Usage::new()
        })
        .unwrap(),
        150
    );
    let miss = Usage {
        input_tokens: 100,
        total_tokens: 100,
        ..Usage::new()
    };
    assert_eq!(warm_hit_rate(&[miss, miss]).unwrap(), 0.0);
    assert!(warm_hit_rate(&[miss]).is_err());
}
