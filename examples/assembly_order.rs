//! Compare staged composition with a fresh assembly of the same final selection.
//! Only the order of activation and removal varies. Both scopes request the same order.
//! Use `--check` to require equal listener order and equal effects on error, too.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use aios_kernel::{
    ComponentSelection, EmitError, Kernel, KernelBuilder, Manifest, Service, ServiceId, Setting,
    Target, Topic, TopicId,
};

type Name = &'static str;
const ORDERS: [[Name; 3]; 6] = [
    ["a", "b", "c"],
    ["a", "c", "b"],
    ["b", "a", "c"],
    ["b", "c", "a"],
    ["c", "a", "b"],
    ["c", "b", "a"],
];

struct Step;
impl Service for Step {
    const ID: ServiceId = ServiceId {
        name: "audit.step",
        major: 1,
    };
    type Api = Name;
}

struct Caller;
impl Service for Caller {
    const ID: ServiceId = ServiceId {
        name: "audit.caller",
        major: 1,
    };
    type Api = ();
}

struct Members;
impl Setting for Members {
    type Value = Vec<Name>;
    fn merge(values: &[&Self::Value]) -> Self::Value {
        values
            .iter()
            .flat_map(|names| names.iter().copied())
            .collect()
    }
}

#[derive(Default)]
struct Signal {
    fail_at: Option<Name>,
    completed: Mutex<Vec<Name>>,
}

impl Topic for Signal {
    const ID: TopicId = TopicId {
        name: "audit.signal",
        major: 1,
    };
    type Payload = Signal;
}

fn build() -> Kernel {
    let mut builder = KernelBuilder::new();
    builder
        .register(
            Manifest::new("caller")
                .uses_group::<Step>("steps", 0)
                .provides::<Caller>(0)
                .reads::<Members>()
                .emits::<Signal>(),
            |ctx| ctx.publish::<Caller>(Box::new(())),
        )
        .unwrap();
    for name in ORDERS[0] {
        builder
            .register(
                Manifest::new(name)
                    .provides_named::<Step>(name, 0)
                    .contributes::<Members>()
                    .observes::<Signal>(),
                move |ctx| {
                    ctx.contribute::<Members>(vec![name])?;
                    ctx.on::<Signal>(move |signal| {
                        if signal.fail_at == Some(name) {
                            return Err("injected listener error".into());
                        }
                        signal.completed.lock().unwrap().push(name);
                        Ok(())
                    })?;
                    ctx.publish_named::<Step>(name, Box::new(name))
                },
            )
            .unwrap();
    }
    builder.build()
}

fn apply(kernel: &Kernel, scope: &str, selected: &BTreeSet<Name>) {
    let members: Vec<_> = selected.iter().copied().map(Some).collect();
    let mut target = vec![ComponentSelection::new("caller").bind_group::<Step>("steps", &members)];
    target.extend(selected.iter().copied().map(ComponentSelection::new));
    let report = kernel.set_target(scope, Target::new(&target)).unwrap();
    assert!(report.suspended.is_empty() && report.unregistered.is_empty());
    let mut permuted = target.clone();
    permuted.reverse();
    let same = kernel.set_target(scope, Target::new(&permuted)).unwrap();
    assert_eq!(report.revision, same.revision);
    kernel
        .commit(
            kernel
                .prepare_configured(&format!("{scope}-manual"), &target)
                .unwrap(),
        )
        .unwrap();
    let retired = kernel.collect_retired(Duration::ZERO);
    assert_eq!(retired.pending, 0);
    for assembly in retired.cleaned {
        assert!(assembly.failures.is_empty());
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Dispatch {
    order: Vec<Name>,
    completed_on_error: Vec<Name>,
}

fn measure(kernel: &Kernel, scope: &str, expected: &[Name]) -> Dispatch {
    let caller = kernel.service::<Caller>(scope).unwrap();
    caller
        .call(|_, ctx| {
            let steps: Vec<_> = ctx
                .dependency_group::<Step>("steps")
                .unwrap()
                .map(|step| step.call(|value, _| *value).unwrap())
                .collect();
            assert_eq!(steps, expected);
            assert_eq!(ctx.setting::<Members>().unwrap(), expected);
            let emit = |fail_at| {
                let signal = Signal {
                    fail_at,
                    ..Signal::default()
                };
                let result = ctx.emit::<Signal>(&signal);
                if let Some(name) = fail_at.filter(|name| expected.contains(name)) {
                    assert!(matches!(
                        result,
                        Err(EmitError::Listener { component, .. }) if component == name
                    ));
                } else {
                    result.unwrap();
                }
                signal.completed.into_inner().unwrap()
            };
            let order = emit(None);
            let mut members = order.clone();
            members.sort_unstable();
            assert_eq!(members, expected);
            let mut completed_on_error = emit(Some("a"));
            completed_on_error.sort_unstable();
            Dispatch {
                order,
                completed_on_error,
            }
        })
        .unwrap()
}

fn main() -> ExitCode {
    let mut paths = BTreeSet::new();
    let mut order_differences = BTreeSet::new();
    let mut completion_differences = BTreeSet::new();
    let mut combinations = 0;
    let mut mismatches = 0;
    for add in ORDERS {
        for remove in ORDERS {
            for mask in 0..8 {
                let kernel = build();
                let mut selected = BTreeSet::new();
                for name in add {
                    selected.insert(name);
                    apply(&kernel, "staged", &selected);
                }
                // The mask selects members by name, independently of their removal order.
                let mut removed = Vec::new();
                for name in remove {
                    let bit = ORDERS[0].iter().position(|&n| n == name).unwrap();
                    if mask & (1 << bit) != 0 {
                        selected.remove(name);
                        removed.push(name);
                        apply(&kernel, "staged", &selected);
                    }
                }
                apply(&kernel, "direct", &selected);
                let expected: Vec<_> = selected.into_iter().collect();
                let staged = measure(&kernel, "staged", &expected);
                let direct = measure(&kernel, "direct", &expected);
                assert_eq!(measure(&kernel, "staged-manual", &expected), staged);
                assert_eq!(measure(&kernel, "direct-manual", &expected), direct);
                let path = (add, removed);
                combinations += 1;
                if staged.order != direct.order {
                    mismatches += 1;
                    order_differences.insert(path.clone());
                }
                if staged.completed_on_error != direct.completed_on_error {
                    completion_differences.insert(path.clone());
                }
                paths.insert(path);
            }
        }
    }
    println!(
        "Service groups, settings and listeners matched across managed and manual assembly in all {combinations} combinations."
    );
    println!("Listener order differed in {mismatches} combinations.");
    println!(
        "{} distinct paths, {} with different listener order, {} with different completed listeners on error.",
        paths.len(),
        order_differences.len(),
        completion_differences.len()
    );
    if std::env::args_os().skip(1).any(|arg| arg == "--check")
        && (!order_differences.is_empty() || !completion_differences.is_empty())
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
