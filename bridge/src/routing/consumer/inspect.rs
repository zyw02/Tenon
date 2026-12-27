//! Bounded read-only discovery, separate from authorization and payload delivery.
use super::*;
use futures_util::{StreamExt, stream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

#[derive(Default)]
pub(super) struct Listing {
    pub candidates: Vec<Candidate>,
    pub unconfirmed: usize,
    pub coverage: SnapshotCoverage,
    pub refresh: Refresh,
}

#[derive(Default)]
pub(super) struct Refresh {
    pub sampled_at: Option<tokio::time::Instant>,
    pub cached: bool,
    // A waiting observer is active demand. Retain its existing import
    // holds only until this wait is cancelled, completed or resampled.
    // This keeps an idle timeout shorter than the refresh period from
    // closing and immediately re-dialing every link in the pool.
    _active: Vec<(Arc<crate::link::Port>, idle::Hold)>,
}

pub(super) struct Inspector {
    // One address hint per confirmed provider. Never a grant to dispatch.
    seen: Mutex<Locators>,
    searches: Searches,
    slots: Semaphore,
}

impl Default for Inspector {
    fn default() -> Self {
        Self {
            seen: Default::default(),
            searches: Default::default(),
            slots: Semaphore::new(FANOUT),
        }
    }
}

impl Inspector {
    pub(super) fn locator(&self, id: &InstanceId) -> Option<Stamp> {
        lock(&self.seen).entries.get(id).cloned()
    }
}

enum Probe {
    Deferred,
    Unanswered,
    Candidate(Candidate),
    Unsupported,
    Absent,
}

// A probe round has one deadline. Share it between groups of up to 32
// outstanding requests. Keep a minimum useful share for large pools, then
// continue from the first deferred grant on the next round.
const SAMPLE_TTL: Duration = Duration::from_millis(50);
const FANOUT: usize = 32;
const MAX_SLICES: u32 = 8;

#[derive(Default)]
struct Sampling {
    cached: Option<Observation>,
    // Independent positions: give every grant a full-window turn, while
    // starting the shorter probes at the first unprobed grant.
    full: usize,
    resume: Option<usize>,
}

// Pool scans and unrelated cold lookups must not queue behind a silent
// peer. Concurrent requests for the same authenticated name join one
// lookup, even when callers supply different instance IDs. Keep the last
// target's short-lived sample for consecutive misses. Sweep every other
// idle flight on entry, including after cancellation.
#[derive(Default)]
struct Searches {
    pool: Arc<AsyncMutex<Sampling>>,
    active: Mutex<BTreeMap<String, Arc<AsyncMutex<Sampling>>>>,
}

impl Searches {
    fn for_peer(&self, focus: Option<&str>) -> Arc<AsyncMutex<Sampling>> {
        let Some(target) = focus else {
            return self.pool.clone();
        };
        let mut active = lock(&self.active);
        active.retain(|name, search| name == target || Arc::strong_count(search) > 1);
        active.entry(target.to_owned()).or_default().clone()
    }
}

#[derive(Default)]
struct Locators {
    entries: BTreeMap<InstanceId, Stamp>,
    // Order only. This never supplies a result or a locator.
    sole_responder: Option<Stamp>,
}

#[derive(Clone, Copy)]
struct ProbeRound {
    full: usize,
    start: usize,
    reserved: usize,
    long: usize,
    total: usize,
    end: tokio::time::Instant,
    window: Duration,
}

impl ProbeRound {
    fn prepare(
        state: &Sampling,
        grants: &mut [Grant],
        window: Duration,
        prior: Option<&Stamp>,
    ) -> Self {
        let total = grants.len();
        // On large pools reserve a quarter of the existing slots for
        // peers whose RTT exceeds a slice. Each new scan advances this
        // contiguous block. The remaining slots keep exploring the pool.
        let reserved = if total > FANOUT { FANOUT / 4 } else { 0 };
        let full = state.full % total;
        grants.rotate_left(full);
        // A single confirmed peer can be the only usable route amid a
        // partition. Recheck it early with a full window, without taking
        // away a rotating slot or skipping a pending continuation.
        let early = if reserved > 0
            && state.resume.is_none()
            && let Some(prior) = prior
        {
            grants[reserved..]
                .iter()
                .position(|g| prior.same_grant(&g.stamp))
        } else {
            None
        };
        let start = match state.resume {
            Some(cursor) => {
                // A continuation inside the rotating block runs there.
                let offset = (cursor % total + total - full) % total;
                offset.saturating_sub(reserved)
            }
            None => early.unwrap_or(0),
        };
        let long = reserved + usize::from(early.is_some());
        grants[reserved..].rotate_left(start);
        Self {
            full,
            start,
            reserved,
            long,
            total,
            end: tokio::time::Instant::now() + window,
            window,
        }
    }

    fn deadline(self, index: usize) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        let end = self.end;
        if now >= end {
            return None;
        }
        if index < self.long || self.total <= FANOUT {
            return Some(end);
        }
        let groups = (self.total - index)
            .div_ceil(FANOUT - self.long)
            .min(MAX_SLICES as usize);
        let share = ((end - now) / groups as u32).max(self.window / MAX_SLICES);
        Some(end.min(now + share))
    }

    fn advance(self, state: &mut Sampling, deferred: usize) {
        state.full = rules::next_probe(self.full, self.total, self.total - self.reserved);
        let next = rules::next_probe(self.start, self.total - self.reserved, deferred);
        state.resume = (deferred != 0).then_some((state.full + next) % self.total);
    }
}

// A partial cold search is only a completion signal for existing waiters.
// It must not become a negative cache, or a regular load sample.
enum Observation {
    Sample(Sample),
    Inconclusive {
        finished: tokio::time::Instant,
        stamps: Vec<Stamp>,
    },
}

struct Sample {
    at: tokio::time::Instant,
    stamps: Vec<Stamp>,
    candidates: Vec<Candidate>,
    unconfirmed: usize,
    coverage: SnapshotCoverage,
}

impl<S: ServiceContract> Router<S> {
    fn providers(&self, node: &Core) -> Vec<String> {
        if self.peers.is_empty() {
            node.members.providers(self.name)
        } else {
            self.peers.iter().cloned().collect()
        }
    }

    // Pruning another search's hints must not pin or start a dialer. This
    // check is for retention only. Dispatch takes a fresh authorized grant.
    fn still_exported(&self, node: &Core, old: &Stamp) -> bool {
        let Some(wire) = node.port(&old.peer).ok().and_then(|p| p.route_wire()) else {
            return false;
        };
        wire.local.epoch == old.epoch
            && lock(&wire.routes)
                .get(self.name)
                .and_then(|v| v.lease(self.pool.issuer.is_some()))
                == Some(old.lease)
    }

    async fn probe(
        &self,
        ctx: &Ctx<'_, Call>,
        node: &Core,
        round: ProbeRound,
        index: usize,
        grant: Grant,
    ) -> Result<(Stamp, Probe)> {
        // One permit budget for list and directed reads. Do not extend
        // the round or count a slot timeout as a wire failure.
        let _slot = match self.inspector.slots.try_acquire() {
            Ok(slot) => slot,
            Err(_) => {
                let Ok(Ok(slot)) =
                    tokio::time::timeout_at(round.end, self.inspector.slots.acquire()).await
                else {
                    return Ok((grant.stamp, Probe::Deferred));
                };
                self.authorize(ctx)?;
                if !self.still_exported(node, &grant.stamp) {
                    return Ok((grant.stamp, Probe::Absent));
                }
                slot
            }
        };
        let Some(until) = round.deadline(index) else {
            return Ok((grant.stamp, Probe::Deferred));
        };
        let req = Request {
            contract: self.pool.clone(),
            action: Action::Inspect,
        };
        let proxy = self.proxy(&grant)?;
        {
            let stats = &mut *lock(&node.members.stats);
            stats.probes = stats.probes.saturating_add(1);
        }
        // Bound sampling with a local monotonic timer. Encoding that
        // short limit as an absolute wire deadline can make every
        // probe look expired on a peer whose clock is slightly ahead.
        // Preserve the original, possibly shorter, caller deadline.
        // Dropping the exchange still sends normal cancellation.
        let reply = tokio::time::timeout_at(until, self.exchange(ctx, &proxy, req)).await;
        let result = match reply {
            Ok(Ok(Reply::Candidate(candidate))) => Probe::Candidate(candidate),
            Ok(Ok(Reply::Rejected(RouteError::Denied | RouteError::Unsupported))) => {
                Probe::Unsupported
            }
            Ok(Ok(_)) => Probe::Absent,
            Err(_) | Ok(Err(_)) => Probe::Unanswered,
        };
        Ok((grant.stamp, result))
    }

    // Lists and legacy IDs share one pool scan. A directed lookup shares
    // only its target's flight. Selection always rechecks the live grant.
    pub(super) async fn inspect(
        &self,
        ctx: &Ctx<'_, Call>,
        node: &Core,
        locate: Option<&InstanceId>,
    ) -> Result<Listing> {
        // Explicitly locating a previously observed id can wait longer than
        // a load sample. Both waits remain inside the caller's budget.
        let window = if locate.is_some() {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(500)
        };
        let joined = tokio::time::Instant::now();
        // A new ingress can locate a tagged ID without waking, probing or
        // waiting for unrelated peers. A hint only selects an Inspect.
        let mut peers = self.providers(node);
        let focus = match locate {
            Some(id) => locator::resolve(id, &peers)?.map(str::to_owned),
            None => None,
        };
        let focus = focus.as_deref();
        let search = self.inspector.searches.for_peer(focus);
        let mut sampling = match search.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                let guard = search.lock().await;
                // The imports might have changed while queued. Never
                // authorize a wake-up based solely on the pre-wait list.
                peers = self.providers(node);
                if let Some(id) = locate
                    && locator::resolve(id, &peers)? != focus
                {
                    return Err(RouteError::Unavailable.into());
                }
                guard
            }
        };
        self.authorize(ctx)?;
        // Wake only the dynamic imports of this pool and share their
        // handshakes. Directed lookups retain only the selected grant.
        let waking = if self.peers.is_empty() {
            node.members.wake(self.name, focus)
        } else {
            vec![]
        };
        if !waking.is_empty() {
            let awake = futures_util::future::join_all(waking.iter().map(|(p, h)| h.ready(p)));
            // A concurrent caller was waiting for this same handshake while
            // queued behind the sampler. Do not restart its wake-up timer.
            let _ = tokio::time::timeout_at(joined + window, awake).await;
            self.authorize(ctx)?;
        }
        let mut unsupported = false;
        let mut connecting = BTreeSet::new();
        let mut stamps = Vec::new();
        let mut wires = Vec::new();
        for peer in &peers {
            if focus.is_some_and(|target| target != peer) {
                continue;
            }
            match self.observe_grant(node, peer) {
                Ok(GrantObservation::Serving(grant)) => {
                    stamps.push(grant.stamp.clone());
                    wires.push(grant);
                }
                Ok(GrantObservation::Connecting) => {
                    connecting.insert(peer.clone());
                }
                Ok(GrantObservation::Absent) => {}
                Err(e) => {
                    unsupported |= e.downcast_ref::<RouteError>() == Some(&RouteError::Unsupported);
                }
            }
        }
        let mut refresh = Refresh {
            sampled_at: None,
            cached: false,
            _active: if locate.is_none() { waking } else { Vec::new() },
        };
        // Another search may have resolved this id while we waited.
        if let Some(id) = locate
            && lock(&self.inspector.seen)
                .entries
                .get(id)
                .is_some_and(|s| stamps.iter().any(|p| s.same_grant(p)))
        {
            return Ok(Listing::default());
        }
        // Multiple overlapping cold lookups should not serialize a full
        // timeout per waiter when a peer is silent. Known ids were checked
        // above. A new call after completion must immediately try again.
        if let Some(Observation::Inconclusive {
            finished,
            stamps: prior,
        }) = &sampling.cached
            && rules::join_search(locate.is_some(), joined < *finished, prior == &stamps)
        {
            let stats = &mut *lock(&node.members.stats);
            stats.joined_searches = stats.joined_searches.saturating_add(1);
            return Err(RouteError::Unavailable.into());
        }
        // One candidate per live grant. A partial sample can serve a list
        // but must not suppress the longer probe for a missing locator.
        if let Some(Observation::Sample(cached)) = &sampling.cached
            && !(unsupported && stamps.is_empty())
            && rules::reuse_sample(
                cached.at.elapsed() < SAMPLE_TTL,
                cached.stamps == stamps,
                locate.is_some(),
                stamps.len(),
                cached.candidates.len(),
                cached.unconfirmed,
            )
        {
            {
                let stats = &mut *lock(&node.members.stats);
                stats.sample_hits = stats.sample_hits.saturating_add(1);
            }
            if locate.is_some() {
                // selected() still checks the exact grant before sending.
                return Ok(Listing::default());
            }
            refresh.sampled_at = Some(cached.at);
            refresh.cached = true;
            return Ok(Listing {
                candidates: cached.candidates.clone(),
                unconfirmed: cached.unconfirmed,
                coverage: SnapshotCoverage {
                    connecting: connecting.len(),
                    ..cached.coverage
                },
                refresh,
            });
        }
        let mut seen = BTreeMap::new();
        let mut unanswered = BTreeMap::new();
        let mut candidates = Vec::new();
        let total = wires.len();
        let mut deferred = 0usize;
        if total != 0 {
            // Preserve the canonical stamp order for cache validation. Only
            // rotate the work list, never the published list of candidates.
            let round = ProbeRound::prepare(
                &sampling,
                &mut wires,
                window,
                lock(&self.inspector.seen).sole_responder.as_ref(),
            );
            let mut work = stream::iter(wires.into_iter().enumerate())
                .map(|(i, grant)| self.probe(ctx, node, round, i, grant))
                .buffer_unordered(FANOUT);
            while let Some(result) = work.next().await {
                let (stamp, reply) = result?;
                match reply {
                    Probe::Candidate(mut c) => {
                        if !valid(c.instance.as_str())
                            || !locator::consistent(&c.instance, &stamp.peer)
                            || seen.insert(c.instance.clone(), stamp.clone()).is_some()
                        {
                            return Err(RouteError::Denied.into());
                        }
                        c.draining |= stamp.admission.draining;
                        candidates.push(c);
                    }
                    Probe::Unsupported => {
                        unsupported = true;
                    }
                    Probe::Unanswered | Probe::Deferred => {
                        let postponed = matches!(reply, Probe::Deferred);
                        deferred += usize::from(postponed);
                        unanswered.insert(stamp.peer.clone(), (stamp, postponed));
                    }
                    Probe::Absent => {}
                }
            }
            if focus.is_none() {
                round.advance(&mut sampling, deferred);
            }
        }
        check_budget(ctx)?;
        // Another probe can keep a round open past a withdrawal. Recheck
        // both answers and timeouts before publishing or retaining hints.
        // A live replacement was not sampled under its current grant.
        let mut replacements = 0;
        let mut revalidate = |old: &Stamp| {
            match self.observe_grant(node, &old.peer).ok()? {
                GrantObservation::Serving(grant) if old.same_grant(&grant.stamp) => {
                    return Some(grant.stamp.admission);
                }
                GrantObservation::Serving(_) => replacements += 1,
                GrantObservation::Connecting => {
                    connecting.insert(old.peer.clone());
                }
                GrantObservation::Absent => {}
            }
            None
        };
        candidates.retain_mut(|c| {
            let Some(old) = seen.get(&c.instance) else {
                return false;
            };
            if let Some(admission) = revalidate(old) {
                c.draining |= admission.draining;
                return true;
            }
            seen.remove(&c.instance);
            false
        });
        // Statistics account for the original work even if a peer retired.
        let pending = unanswered.len();
        unanswered.retain(|_, (old, _)| revalidate(old).is_some());
        let postponed = unanswered
            .values()
            .filter(|(_, postponed)| *postponed)
            .count();
        let mut coverage = SnapshotCoverage {
            connecting: 0,
            unanswered: unanswered.len() - postponed,
            deferred: postponed + replacements,
        };
        for peer in connecting {
            match self.observe_grant(node, &peer) {
                Ok(GrantObservation::Connecting) => coverage.connecting += 1,
                Ok(GrantObservation::Serving(_)) => coverage.deferred += 1,
                _ => {}
            }
        }
        let unconfirmed = coverage.unanswered + coverage.deferred;
        candidates.sort_by(|a, b| a.instance.cmp(&b.instance));
        // Only actual replies that survived grant revalidation qualify.
        // Unanswered peers retained for directed calls are not responses.
        let sole_responder = match candidates.as_slice() {
            [only] => seen.get(&only.instance).cloned(),
            _ => None,
        };
        {
            let mut locators = lock(&self.inspector.seen);
            let known = &mut locators.entries;
            // A slow load probe removes a candidate from the selection view
            // but must not erase the route to a previously located instance.
            // Preserve at most one locator for an unanswered, unchanged grant.
            // Explicit rejection, withdrawal, or a new epoch/lease forgets it.
            if pending != 0 {
                let mut retained = 0;
                for (id, old) in known.iter() {
                    if let Some((live, _)) = unanswered.get(&old.peer)
                        && old.same_grant(live)
                    {
                        if seen.insert(id.clone(), live.clone()).is_some() {
                            return Err(RouteError::Denied.into());
                        }
                        retained += 1;
                    }
                }
                let stats = &mut *lock(&node.members.stats);
                stats.failed_probes = stats
                    .failed_probes
                    .saturating_add((pending - deferred) as u64);
                stats.deferred_probes = stats.deferred_probes.saturating_add(deferred as u64);
                stats.retained_locators = stats.retained_locators.saturating_add(retained);
            }
            // A parallel inspection can confirm a newly imported peer or a
            // replacement while this older round is in flight. Only replace
            // the grants we sampled. Preserve the newer locator iff its
            // exact grant is still active. Stamps are in canonical order.
            let still_current = |old: &Stamp| {
                let sampled = stamps
                    .binary_search_by(|s| s.peer.cmp(&old.peer))
                    .is_ok_and(|i| old.same_grant(&stamps[i]));
                !sampled && self.still_exported(node, old)
            };
            if let Some(target) = focus {
                // Replace only the inspected peer. Prune retired imports so
                // repeated cold lookups cannot grow the cache across churn.
                // Both the static and dynamic name lists are in BTree order.
                if seen
                    .keys()
                    .any(|id| known.get(id).is_some_and(|old| old.peer != target))
                {
                    return Err(RouteError::Denied.into());
                }
                known.retain(|_, old| {
                    (old.peer != target && peers.binary_search(&old.peer).is_ok())
                        || still_current(old)
                });
                known.append(&mut seen);
            } else {
                for (id, old) in known.iter() {
                    if !seen.contains_key(id) && still_current(old) {
                        seen.insert(id.clone(), old.clone());
                    }
                }
                *known = seen;
            }
            locators.sole_responder = sole_responder;
        }
        if candidates.is_empty() && coverage.complete() && unsupported {
            sampling.cached = None;
            return Err(RouteError::Unsupported.into());
        }
        // Each flight retains at most one observation, never a set of
        // caller-supplied IDs. A partial cold lookup is not a list.
        let complete = !stamps.is_empty() && candidates.len() == stamps.len();
        let at = tokio::time::Instant::now();
        refresh.sampled_at = Some(at);
        sampling.cached = Some(if locate.is_some() && !complete {
            Observation::Inconclusive {
                finished: at,
                stamps,
            }
        } else {
            Observation::Sample(Sample {
                at,
                stamps,
                candidates: candidates.clone(),
                unconfirmed,
                coverage,
            })
        });
        Ok(Listing {
            candidates,
            unconfirmed,
            coverage,
            refresh,
        })
    }
}
