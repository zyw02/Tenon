//! Interop host profile: one caller runtime thread, two separately approved
//! generations of the same synchronous plugin, one 100 ms cold start.
use super::*;
use std::{sync::Arc, time::Instant};
#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit measurement, use release mode without other load"]
async fn requests_during_activation() {
    let lab = Lab::new();
    let first = lab.build("startup_load.rs", "v1");
    let second = lab.build("startup_load.rs", "v2");
    let count: usize = std::env::var("AIOS_REQUESTS")
        .unwrap_or("1000".into())
        .parse()
        .unwrap();
    let rounds: usize = std::env::var("AIOS_ROUNDS")
        .unwrap_or("5".into())
        .parse()
        .unwrap();
    for round in 0..rounds {
        let h = Host::new(BUDGET, 4, WAIT).unwrap();
        let mut contracts = Contracts::new();
        contracts.add::<TextService>().unwrap();
        let mut builder = host::builder();
        let default_limits = std::env::var_os("AIOS_DEFAULT_LIMITS").is_some();
        if !default_limits {
            builder.service_channel(
                "text-provider",
                host::ChannelLimits::new(
                    1.try_into().unwrap(),
                    host::QueueLimits::new(2000, 1 << 20).unwrap(),
                ),
            );
        }
        let binding = contracts
            .resolve("text-provider", spec())
            .unwrap()
            .register(&mut builder, &h)
            .unwrap();
        let k = builder.build();
        let k = Arc::new(k);
        let old = binding.select(SCOPE, artifact(&first, ""));
        k.set_target(SCOPE, Target::new(&[old.selection()]))
            .unwrap();
        let service = Arc::new(k.service::<TextService>(SCOPE).unwrap());
        assert_eq!(
            TextService::bind(&service).read_value(0).await.unwrap(),
            "v1-0"
        );
        let next = artifact(&second, "slow");
        let mut tasks = tokio::task::JoinSet::new();
        let (tx, gate) = tokio::sync::watch::channel(None::<Instant>);
        for i in 0..count as u64 {
            let kernel = k.clone();
            let mut ready = gate.clone();
            tasks.spawn(async move {
                ready.changed().await.unwrap();
                let start = ready.borrow().unwrap();
                // Select on admission. Handles captured before the barrier intentionally go stale on replacement.
                let service = kernel.service::<TextService>(SCOPE).unwrap();
                let result = TextService::bind(&service).read_value(i).await;
                (i, start.elapsed().as_secs_f64() * 1000., result)
            });
        }
        tokio::task::yield_now().await;
        let start = Instant::now();
        tx.send(Some(start)).unwrap();
        let (t, (mut times, from_old, busy)) = tokio::join!(biased;
            async {
                assert!(old.replace(next).await.unwrap());
                start.elapsed().as_secs_f64()*1000.
            },
            async {
                let mut times=Vec::with_capacity(count);
                let mut old=0;
                let mut busy=0;
                while let Some(r)=tasks.join_next().await{
                    let (i,elapsed,result)=r.unwrap();
                    let value=match result{
                        Ok(v)=>v,
                        Err(e) if default_limits && matches!(e.downcast_ref::<CallError>(),Some(CallError::Scheduling(ScheduleError::Busy)))=>{busy+=1;continue;},
                        Err(e)=>panic!("unexpected service failure {e:?}"),
                    };
                    if value==format!("v1-{i}"){old+=1;}else{assert_eq!(value,format!("v2-{i}"));}
                    times.push(elapsed);
                }
                (times,old,busy)
            }
        );
        assert_eq!(times.len() + busy, count);
        times.sort_by(f64::total_cmp);
        let pct = |x: usize| times[(x * times.len()).div_ceil(100) - 1];
        let live = k.service::<TextService>(SCOPE).unwrap();
        assert_eq!(
            TextService::bind(&live).read_value(0).await.unwrap(),
            "v2-0"
        );
        println!(
            "METRIC {}",
            serde_json::json!({
                "kind":"swap","round":round,"n":count,"p50":pct(50),"p95":pct(95),"p99":pct(99),
                "last":pct(100),"old":from_old,"swap_ms":t,"before_switch":times.iter().filter(|&&x|x<t).count(),
                "ok":times.len(),"busy":busy,"default":default_limits
            })
        );
        unload(&k, &h);
    }
}
