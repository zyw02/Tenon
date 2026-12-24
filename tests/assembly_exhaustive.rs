//! Differential check through the public API. The oracle enumerates subsets
//! directly and does not use Kernel::plan, topological sorting or rules::runnable.
use aios_kernel::{Kernel, KernelBuilder, Manifest, RegistrySnapshot, Service, ServiceId, Target};

const IDS: [&str; 4] = ["d", "b", "a", "c"];
const MASKS: u8 = 1 << IDS.len();

struct Value;
impl Service for Value {
    const ID: ServiceId = ServiceId {
        name: "graph.node",
        major: 1,
    };
    type Api = usize;
}

fn members(mask: u8) -> impl Iterator<Item = usize> {
    (0..IDS.len()).filter(move |i| mask & (1 << i) != 0)
}

fn graph(mut number: u8) -> [u8; 4] {
    std::array::from_fn(|node| {
        let providers = number & ((1 << node) - 1);
        number >>= node;
        providers
    })
}

// The greatest closed subset of the reported healthy components is
// the union of every subset whose mandatory providers are also inside.
fn oracle(edges: &[u8; 4], healthy: u8) -> u8 {
    (0..MASKS)
        .filter(|subset| {
            subset & !healthy == 0 && members(*subset).all(|i| edges[i] & !subset == 0)
        })
        .fold(0, |bits, subset| bits | subset)
}

fn launch(edges: &[u8; 4]) -> Kernel {
    let mut builder = KernelBuilder::new();
    builder.retirement_limit(std::num::NonZeroUsize::MIN);
    for (node, id) in IDS.iter().copied().enumerate() {
        let mut manifest = Manifest::new(id).provides_named::<Value>(id, 0);
        for provider in members(edges[node]) {
            manifest = manifest.requires_named::<Value>(IDS[provider], 0);
        }
        builder
            .register(manifest, move |ctx| {
                ctx.publish_named::<Value>(id, Box::new(node))
            })
            .unwrap();
    }
    let kernel = builder.build();
    kernel.set_target("scope", Target::from_ids(&IDS)).unwrap();
    kernel
}

fn submit(kernel: &Kernel, snapshot: &RegistrySnapshot, mask: u8) -> RegistrySnapshot {
    let ids: Vec<_> = members(mask).map(|id| IDS[id]).collect();
    let ticket = kernel.begin_availability_observation(snapshot).unwrap();
    let status = kernel.report_availability(ticket, &ids).unwrap();
    let current = kernel.registry("scope").unwrap();
    assert_eq!(current.revision(), status.revision);
    assert_eq!(current.components.len(), status.components.len());
    current
}

#[test]
fn every_four_node_dag_in_one_topological_order_and_each_pair_of_health_masks() {
    let mut checked = 0;
    for n in 0..64 {
        let edges = graph(n);
        let kernel = launch(&edges);
        let mut snapshot = kernel.registry("scope").unwrap();
        for before in 0..MASKS {
            for after in 0..MASKS {
                let previous = submit(&kernel, &snapshot, before);
                snapshot = submit(&kernel, &previous, after);
                let expected = oracle(&edges, after);
                assert_eq!(snapshot.services.len(), expected.count_ones() as usize);
                assert_eq!(snapshot.components.len(), snapshot.services.len());
                assert_eq!(
                    kernel.target_report("scope").unwrap().suspended.len(),
                    IDS.len() - snapshot.components.len()
                );
                for (node, id) in IDS.iter().copied().enumerate() {
                    let live = kernel.service_named::<Value>("scope", id);
                    let observed = snapshot.services.iter().find(|s| s.binding.provider == id);
                    let wanted = expected & (1 << node) != 0;
                    assert_eq!(
                        observed.is_some(),
                        wanted,
                        "graph={n} {before}->{after} {id}"
                    );
                    assert_eq!(live.is_some(), wanted, "graph={n} {before}->{after} {id}");
                    if let Some(handle) = live {
                        let current = observed.unwrap();
                        assert!(current.available);
                        if let Some(held) =
                            previous.services.iter().find(|s| s.binding.provider == id)
                        {
                            assert!(current.origin.same_instance(&held.origin));
                        }
                        handle
                            .call(|actual, ctx| {
                                assert_eq!(*actual, node);
                                for provider in members(edges[node]) {
                                    let value = ctx.with_dependency_named::<Value, _>(
                                        IDS[provider],
                                        |v, _| *v,
                                    );
                                    assert_eq!(value, Ok(provider));
                                }
                            })
                            .unwrap();
                    }
                }
                if before == after {
                    assert_eq!(previous.revision(), snapshot.revision());
                }
                let usage = kernel.scope_usage("scope").unwrap();
                assert_eq!(usage.retirements, 0);
                assert_eq!(usage.component_instances, snapshot.components.len());
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 16_384);
}

#[test]
fn every_loop_free_four_node_digraph_has_the_least_valid_order_or_a_real_cycle() {
    use aios_kernel::{AssemblyError, Catalog};

    // Enumerate independent candidate permutations, with no graph traversal.
    let mut permutations = Vec::new();
    for digits in 0u16..256 {
        let p: [usize; 4] = std::array::from_fn(|i| usize::from((digits >> (i * 2)) & 3));
        if p.iter().fold(0u8, |bits, &i| bits | 1 << i) == MASKS - 1 {
            permutations.push(p);
        }
    }
    permutations.sort_by_key(|order| order.map(|i| IDS[i]));
    assert_eq!(permutations.len(), 24);
    let mut valid = 0;
    let mut cyclic = 0;
    for bits in 0u16..4096 {
        let mut bit = 0;
        let mut edges = [0u8; 4];
        let mut catalog = Catalog::new();
        for (i, id) in IDS.iter().copied().enumerate() {
            let mut manifest = Manifest::new(id).provides_named::<Value>(id, 0);
            for (j, provider) in IDS.iter().copied().enumerate() {
                if i == j {
                    continue;
                }
                if bits & (1 << bit) != 0 {
                    edges[i] |= 1 << j;
                    manifest = manifest.requires_named::<Value>(provider, 0);
                }
                bit += 1;
            }
            catalog.register(manifest).unwrap();
        }
        let expected = permutations.iter().find(|p| {
            let mut earlier = 0u8;
            p.iter().all(|&node| {
                let ready = edges[node] & !earlier == 0;
                earlier |= 1 << node;
                ready
            })
        });
        let result = catalog.plan(&IDS);
        let mut reversed = IDS;
        reversed.reverse();
        assert_eq!(result, catalog.plan(&reversed));
        match (expected, result) {
            (Some(order), Ok(plan)) => {
                valid += 1;
                assert_eq!(plan.startup_order(), order.map(|i| IDS[i]));
            }
            (None, Err(AssemblyError::DependencyCycle(path))) => {
                cyclic += 1;
                assert!(path.len() >= 3 && path.first() == path.last());
                for edge in path.windows(2) {
                    let i = IDS.iter().position(|&id| id == edge[0]).unwrap();
                    let j = IDS.iter().position(|&id| id == edge[1]).unwrap();
                    assert_ne!(edges[i] & (1 << j), 0);
                }
            }
            (expected, result) => panic!("unmatched graph {bits}: {expected:?}, {result:?}"),
        }
    }
    assert_eq!((valid, cyclic), (543, 3553));
}
