use super::*;
use tokio::runtime::Builder;
use tokio::time::{sleep, timeout};

fn worker() -> Peer {
    Peer::start(
        &command(vec![file("tests/channel-worker.mjs")]),
        concurrent(),
    )
    .unwrap()
}

fn run(test: impl Future<Output = Result<()>>) {
    Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(timeout_test(test))
        .unwrap()
}

async fn timeout_test(test: impl Future<Output = Result<()>>) -> Result<()> {
    timeout(Duration::from_secs(4), test).await?
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn abort_holds_credit_until_terminal_and_leaves_other_requests_live() {
    let peer = worker();
    run(async {
        let mut slow = peer.start_async("running", Value::Null, None, true).await?;
        assert!(matches!(slow.next().await?, Incoming::Callback(_, _)));
        slow.respond(async { Ok(Value::Null) }).await?;
        drop(slow);
        let mut witness = peer.start_async("witness", Value::Null, None, true).await?;
        assert!(matches!(witness.next().await?, Incoming::Callback(_, _)));
        assert_eq!(peer.transport.routes.lock().unwrap().active.len(), 2);
        assert!(
            timeout(
                Duration::from_millis(20),
                peer.start_async("echo", Value::Null, None, false)
            )
            .await
            .is_err()
        );
        witness.respond(async { Ok(Value::Null) }).await?;
        assert_eq!(witness.leaf().await?, "done");
        assert_eq!(
            peer.start_async("echo", json!(7), None, false)
                .await?
                .leaf()
                .await?,
            7
        );
        peer.shutdown()
    });
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn synchronous_unmount_helps_a_pending_abort_on_the_only_executor_thread() {
    let peer = worker();
    run(async {
        let mut slow = peer
            .start_async("delayedAck", Value::Null, Some(7), true)
            .await?;
        assert!(matches!(slow.next().await?, Incoming::Callback(_, _)));
        slow.respond(async { Ok(Value::Null) }).await?;
        drop(slow);
        // Deliberately no yield here. The reader can deliver the terminal
        // frame but the spawned drain has not had a chance to run.
        peer.release_instance(7)?;
        assert!(peer.transport.routes.lock().unwrap().active.is_empty());
        assert_eq!(
            peer.start_async("echo", json!(7), None, false)
                .await?
                .leaf()
                .await?,
            7
        );
        peer.shutdown()
    });
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn same_executor_thread_is_not_a_parent_and_nested_abort_waits_for_child() {
    let peer = worker();
    run(async {
        let mut parent = peer.start_async("viaHost", json!(4), None, true).await?;
        assert!(matches!(parent.next().await?, Incoming::Callback(_, _)));
        // Same OS thread, unrelated future. The second root consumes the last slot.
        let other = peer.start_async("echo", json!(3), None, false).await?;
        assert!(
            timeout(
                Duration::from_millis(15),
                peer.start_async("echo", json!(2), None, false)
            )
            .await
            .is_err()
        );
        parent
            .respond(async {
                let mut child = peer.start_async("viaHost", json!(9), None, true).await?;
                assert!(matches!(child.next().await?, Incoming::Callback(_, _)));
                drop(child);
                Ok(json!(8))
            })
            .await?;
        assert_eq!(parent.leaf().await?, 8);
        assert_eq!(other.leaf().await?, 3);
        peer.shutdown()
    });
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn noncooperative_remote_is_retired_instead_of_reusing_its_credit() {
    let peer = worker();
    run(async {
        let mut broken = peer.start_async("hung", Value::Null, None, true).await?;
        assert!(matches!(broken.next().await?, Incoming::Callback(_, _)));
        broken.respond(async { Ok(Value::Null) }).await?;
        drop(broken);
        while peer.check_alive().is_ok() {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            peer.start_async("echo", Value::Null, None, false)
                .await
                .is_err()
        );
        Ok(())
    });
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn disconnect_wakes_active_and_queued_calls() {
    let peer = worker();
    run(async {
        let a = peer
            .start_async("disconnect", Value::Null, None, false)
            .await?;
        let b = peer
            .start_async("disconnect", Value::Null, None, false)
            .await?;
        assert!(
            peer.start_async("echo", Value::Null, None, false)
                .await
                .is_err()
        );
        assert!(a.leaf().await.is_err());
        assert!(b.leaf().await.is_err());
        Ok(())
    });
}
