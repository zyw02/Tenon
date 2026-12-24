//! Repeat the 1,450,279-byte JSON aggregation previously exercised with
//! AgentCore. Only the workload crosses projects, including the checked totals.
use super::*;
use aios_agent::{
    Cancelled, Inference, InferenceResult, Message, Model, ModelRequest, Result, Tool, ToolCall,
    ToolCatalog, ToolListing, ToolOutcome, ToolProvider, ToolSpec,
};
use aios_kernel::{KernelBuilder, Manifest};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

#[derive(Deserialize)]
struct Job {
    steps: Vec<Step>,
}
#[derive(Deserialize)]
struct Step {
    calls: Vec<Call>,
}
#[derive(Deserialize)]
struct Call {
    failed: bool,
}

pub const MODEL: &str = "trace-model";
pub const TOOL: &str = "trace-stats";

pub struct Stats {
    data: Vec<u8>,
    calls: Vec<AtomicUsize>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl Stats {
    pub fn build(path: &str, n: usize) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            data: std::fs::read(path)?,
            calls: (0..n).map(|_| AtomicUsize::default()).collect(),
            active: AtomicUsize::default(),
            peak: AtomicUsize::default(),
        }))
    }
    pub fn verify(&self, samples: &[Value]) -> Value {
        assert_eq!(self.active.load(SeqCst), 0);
        for sample in samples {
            let i = sample["id"].as_u64().unwrap() as usize;
            assert_eq!(
                self.calls[i].load(SeqCst),
                usize::from(sample["status"] == "ok")
            );
        }
        json!({"bytes":self.data.len(),"peak":self.peak.load(SeqCst)})
    }
}

struct Replay;

impl Inference for Replay {
    fn infer(&self, req: ModelRequest, _: &AtomicBool) -> Result<InferenceResult> {
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "trace_stats");
        let Message::User(text) = &req.messages[0] else {
            panic!("missing user")
        };
        let i: usize = text.strip_prefix("trace_stats ").unwrap().parse()?;
        let key = format!("stats-{i}");
        match req.messages.as_slice() {
            [_] => Ok(InferenceResult::Calls(vec![ToolCall {
                id: key,
                name: "trace_stats".into(),
                arguments: json!({"request":i}),
            }])),
            [
                _,
                Message::Calls(calls),
                Message::ToolResult { id, outcome },
            ] => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, key);
                assert_eq!(id, &key);
                assert!(!outcome.failed);
                assert_eq!(
                    outcome.data,
                    json!({"request":i,"tasks":1000,"steps":4043,"tools":5604,"failed":239})
                );
                Ok(InferenceResult::Answer(outcome.data.to_string()))
            }
            _ => panic!("unexpected history"),
        }
    }
}

impl ToolListing for Replay {
    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec {
            name: "trace_stats".into(),
            description: "Count tasks, steps and failed tool calls".into(),
            input_schema: json!({"type":"object","required":["request"],
                "properties":{"request":{"type":"integer"}}}),
            timeout_ms: None,
            cooperative_cancel: false,
        }])
    }
}

struct Handler(Arc<Stats>);
impl ToolProvider for Handler {
    fn execute(&self, call: ToolCall, _: &Cancelled<'_>) -> Result<ToolOutcome> {
        let meter = &self.0;
        let i = call.arguments["request"].as_u64().unwrap() as usize;
        assert_eq!(meter.calls[i].fetch_add(1, SeqCst), 0);
        meter
            .peak
            .fetch_max(meter.active.fetch_add(1, SeqCst) + 1, SeqCst);
        let jobs: Vec<Job> = serde_json::from_slice(std::hint::black_box(&meter.data))?;
        let (mut steps, mut tools, mut failed) = (0, 0, 0);
        for job in &jobs {
            steps += job.steps.len();
            for step in &job.steps {
                tools += step.calls.len();
                failed += step.calls.iter().filter(|c| c.failed).count();
            }
        }
        let data =
            json!({"request":i, "tasks":jobs.len(), "steps":steps, "tools":tools, "failed":failed});
        drop(jobs);
        meter.active.fetch_sub(1, SeqCst);
        Ok(ToolOutcome {
            failed: false,
            data,
            code: None,
        })
    }
}

pub fn register(builder: &mut KernelBuilder, stats: Arc<Stats>) -> Result<()> {
    builder.register(Manifest::new(MODEL).provides::<Model>(0), |ctx| {
        ctx.publish::<Model>(Box::new(Replay))
    })?;
    builder.register(
        Manifest::new(TOOL)
            .provides_named::<ToolCatalog>(TOOL, 0)
            .provides_named::<Tool>(TOOL, 0),
        move |ctx| {
            ctx.publish_named::<ToolCatalog>(TOOL, Box::new(Replay))?;
            ctx.publish_named::<Tool>(TOOL, Box::new(Handler(stats.clone())))
        },
    )?;
    Ok(())
}
