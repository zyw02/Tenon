use super::*;
use std::task::Wake;

struct Record(u64, Arc<Mutex<Vec<u64>>>);

impl Wake for Record {
    fn wake(self: Arc<Self>) {
        self.1.lock().unwrap().push(self.0);
    }
}

#[test]
fn due_prefix_skips_cancelled_slots_and_merges_ties_in_ticket_order() {
    let epoch = Instant::now();
    let at = |ns| epoch + Duration::from_nanos(ns);
    let mut queue = Queue::default();
    let mut live = BTreeMap::new();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let mut add = |kind, ns, id| {
        let key = (at(ns), id);
        live.insert(key, id);
        queue.insert(key, Arc::new(Record(id, trace.clone())).into(), kind);
    };
    // The earliest budget precedes the equal-time alarms. The last
    // equal-time alarm must spill to the tree behind them.
    add(Kind::Budget, 5, 0);
    for id in 1..=48 {
        add(Kind::Alarm, id / 4, id);
    }
    add(Kind::Alarm, 5, 49);
    add(Kind::Budget, 16, 50);
    assert!(queue.other.contains_key(&(at(5), 49)));
    // Holes both inside and immediately after a due prefix.
    for id in [2, 9, 12, 13, 21, 36] {
        let key = (at(id / 4), id);
        live.remove(&key).unwrap();
        drop(queue.remove(&key).unwrap());
    }

    for cutoff in [0, 2, 4, 5, 7, 12, 16] {
        let now = at(cutoff);
        let mut wakes = WakeBatch::default();
        queue.claim(now, &mut wakes);
        assert!(trace.lock().unwrap().is_empty());
        let mut expected = Vec::new();
        while live.first_key_value().is_some_and(|(key, _)| key.0 <= now) {
            expected.push(live.pop_first().unwrap().1);
        }
        drop(wakes);
        assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), expected);
        assert_eq!(queue.first(), live.first_key_value().map(|(&key, _)| key));
        for run in &queue.runs {
            assert_eq!(
                run.holes,
                run.ordered.iter().filter(|(_, w)| w.is_none()).count()
            );
        }
    }
    assert!(queue.is_empty());
}
