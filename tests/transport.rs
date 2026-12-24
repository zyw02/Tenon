#![cfg(feature = "transport")]
use aios_kernel::transport::RequestQueue;

#[test]
fn blocked_target_does_not_prevent_another_target_from_progressing() {
    let mut q = RequestQueue::new(6, 12);
    for (key, request) in [('a', 1), ('a', 2), ('b', 3), ('c', 4), ('a', 5), ('b', 6)] {
        q.try_push(key, 2, request).unwrap();
    }
    assert_eq!(q.try_push('d', 0, 7), Err(7));
    assert_eq!(q.next_eligible(|key| *key != 'a'), Some(&3));
    assert_eq!(q.take(&'b'), Some(3));
    assert_eq!(q.next_eligible(|_| true), Some(&4));
    assert_eq!(q.take(&'c'), Some(4));
    assert_eq!(q.take(&'a'), Some(1));
    assert_eq!(q.next_eligible(|_| true), Some(&6));
    assert_eq!(q.take(&'b'), Some(6));
    assert_eq!(q.take(&'a'), Some(2));
    assert_eq!(q.take(&'a'), Some(5));
    assert_eq!((q.waiting(), q.queued_bytes()), (0, 0));
}

#[test]
fn withdrawal_keeps_turn_and_releases_exactly_one_charge() {
    let mut q = RequestQueue::new(4, 9);
    q.try_push('a', 2, 1).unwrap();
    q.try_push('b', 3, 2).unwrap();
    q.try_push('a', 4, 3).unwrap();
    assert_eq!(q.try_push('b', usize::MAX, 4), Err(4));
    assert_eq!(q.try_push('b', 1, 4), Err(4));
    assert_eq!(q.withdraw(&'a', |id| *id == 1), Some(1));
    assert_eq!(q.withdraw(&'a', |id| *id == 1), None);
    assert_eq!((q.waiting(), q.queued_bytes()), (2, 7));
    assert_eq!(q.next_eligible(|_| true), Some(&3));
    q.try_push('c', 2, 4).unwrap();
    assert_eq!((q.waiting(), q.queued_bytes()), (3, 9));
}
