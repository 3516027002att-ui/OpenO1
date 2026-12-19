use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use openo1_tools::ApprovalRequirement;
use openo1_tools::FunctionToolSpec;
use openo1_tools::ToolCall;
use openo1_tools::ToolCallRuntime;
use openo1_tools::ToolContext;
use openo1_tools::ToolError;
use openo1_tools::ToolHandler;
use openo1_tools::ToolInvocation;
use openo1_tools::ToolPayload;
use openo1_tools::ToolRegistryBuilder;
use openo1_tools::ToolResult;
use openo1_tools::ToolRouter;
use openo1_tools::ToolSpec;

struct BenchTool {
    delay: Duration,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolHandler for BenchTool {
    fn name(&self) -> &'static str {
        "tool_batch_bench"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        None
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().to_owned(),
            description: "Synthetic tool batch benchmark".to_owned(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn approval_requirement(
        &self,
        _invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_active.fetch_max(active, Ordering::Relaxed);
        if self.delay.is_zero() {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(self.delay).await;
        }
        self.active.fetch_sub(1, Ordering::Relaxed);
        Ok(ToolResult::ok(invocation.call_id))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = std::env::var("OPENO1_TOOL_BATCH_BENCH_SAMPLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(3, 200);
    let batch_sizes = [1usize, 8, 32, 128, 512];
    let delays = [
        ("yield", Duration::ZERO),
        ("sleep_2ms", Duration::from_millis(2)),
    ];
    let context = Arc::new(ToolContext::new(
        std::env::current_dir()?,
        std::env::current_dir()?,
    ));

    println!("samples={samples}; MAX_IN_FLIGHT_TOOL_CALLS=32");
    for (scenario, delay) in delays {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistryBuilder::new()
            .register(BenchTool {
                delay,
                active: active.clone(),
                max_active: max_active.clone(),
            })
            .build();
        let runtime = ToolCallRuntime::new(Arc::new(ToolRouter::new(registry)));

        for batch_size in batch_sizes {
            let calls = make_calls(batch_size);
            // Warm the handler, coordinator and runtime before taking samples.
            black_box(
                runtime
                    .execute_batch(calls.clone(), Arc::clone(&context))
                    .await,
            );
            let mut elapsed = Vec::with_capacity(samples);
            for _ in 0..samples {
                let started = Instant::now();
                let results = runtime
                    .execute_batch(calls.clone(), Arc::clone(&context))
                    .await;
                let duration = started.elapsed();
                if results.len() != batch_size || results.iter().any(|(_, result)| !result.success)
                {
                    return Err(format!("tool batch failed for {batch_size} calls").into());
                }
                elapsed.push(duration);
                black_box(results);
            }
            report(
                scenario,
                batch_size,
                &elapsed,
                max_active.swap(0, Ordering::Relaxed),
            );
        }
    }
    Ok(())
}

fn make_calls(batch_size: usize) -> Vec<ToolCall> {
    (0..batch_size)
        .map(|index| ToolCall {
            call_id: format!("bench-{index}"),
            name: "tool_batch_bench".to_owned(),
            payload: ToolPayload::Function {
                arguments: "{}".to_owned(),
            },
        })
        .collect()
}

fn report(scenario: &str, batch_size: usize, elapsed: &[Duration], max_active: usize) {
    let mut sorted = elapsed.to_vec();
    sorted.sort_unstable();
    let p50 = percentile(&sorted, 50);
    let p95 = percentile(&sorted, 95);
    println!(
        "scenario={scenario:<8} batch={batch_size:>3} p50={:>8.3}ms p95={:>8.3}ms calls_per_s={:>10.1} max_active={max_active}",
        p50.as_secs_f64() * 1_000.0,
        p95.as_secs_f64() * 1_000.0,
        batch_size as f64 / p50.as_secs_f64(),
    );
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    samples[(samples.len() - 1) * percentile / 100]
}
