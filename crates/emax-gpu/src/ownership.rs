//! The ownership ledger: every GPU-visible resource's home and last-use fence value per
//! queue, the title ranges a submission declares it may write, and retirement, which drops an
//! object only after every queue has passed its last use.
//!
//! An id the ledger never registered, or one already forgotten, is never reported as idle:
//! `last_use` and `forget` return `None`, `is_idle` returns `false`, `may_move` returns
//! [`GpuError::Busy`], and `touch` is ignored with a warning. Callers cannot mistake an unknown
//! resource for one that may move.

use std::collections::hash_map::Entry as MapEntry;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use tracing::{trace, warn};

use crate::error::GpuError;
use crate::memory::WindowId;

/// The number of queue kinds the ledger keeps a last use for.
pub const QUEUES: usize = 3;

/// Which queue a last use or a range claim belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueKind {
    Direct = 0,
    Compute = 1,
    Copy = 2,
}

/// One completed fence value per queue, in [`QueueKind`] order.
pub type Values = [u64; QUEUES];

const _: () = assert!(QueueKind::Copy as usize + 1 == QUEUES);

/// A resource's identity within one [`Ledger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceId(pub u64);

/// Where a resource's bytes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    /// Inside the open in-place window `window`, `offset` bytes into it.
    InPlace { window: WindowId, offset: u64 },
    /// In VRAM emax allocates itself. G1 defines it for G2's logic tests and never creates one
    /// outside tests.
    Vram,
}

struct Entry {
    #[expect(dead_code, reason = "G2 reads the home when it decides a move")]
    home: Home,
    #[expect(dead_code, reason = "G2 reads the length when it copies the resource")]
    len: u64,
    last_use: Values,
}

struct Claim {
    submission: u64,
    queue: QueueKind,
    value: u64,
    va: u64,
    len: u64,
}

#[derive(Default)]
struct State {
    resources: HashMap<ResourceId, Entry>,
    claims: Vec<Claim>,
    next: u64,
}

/// What every GPU-visible resource owns: its home, its last use per queue, and the range
/// claims submissions declare until their queue passes them.
pub struct Ledger {
    state: Mutex<State>,
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    /// Records a resource with `len` bytes in `home` and returns its id.
    pub fn register(&self, home: Home, len: u64) -> ResourceId {
        let mut state = self.lock();
        loop {
            let id = ResourceId(state.next);
            state.next = state.next.wrapping_add(1);
            if let MapEntry::Vacant(slot) = state.resources.entry(id) {
                slot.insert(Entry {
                    home,
                    len,
                    last_use: [0; QUEUES],
                });
                return id;
            }
        }
    }

    /// Records that queue `queue` used the resource at fence value `value`. The ledger keeps
    /// the largest value per queue.
    pub fn touch(&self, id: ResourceId, queue: QueueKind, value: u64) {
        let mut state = self.lock();
        let _ = touch_locked(&mut state, id, queue, value);
    }

    /// Applies one submission's declared touches and claims and keeps the state lock until the
    /// [`StagedBatch`] is committed or dropped, so no reader observes half a batch or a batch
    /// from an enqueue that was not accepted.
    ///
    /// The claims are appended in submission order and the touched resources keep the largest
    /// value per queue, exactly like [`Ledger::touch`] and [`Ledger::claim`]. An unknown resource
    /// is ignored with the same warning [`Ledger::touch`] gives.
    #[must_use = "a staged batch is rolled back unless it is committed"]
    pub(crate) fn stage(
        &self,
        submission: u64,
        queue: QueueKind,
        value: u64,
        touches: &[ResourceId],
        claims: &[(u64, u64)],
    ) -> StagedBatch<'_> {
        let state = self.lock();
        // The batch owns the guard before anything is applied, so a panic anywhere below still
        // rolls back what this batch staged. The realistic panic is a tracing subscriber that
        // unwinds on the unknown-resource warning; an unwinding `stage` without the batch would
        // otherwise leave the batch applied with no owner to restore it.
        let mut batch = StagedBatch {
            touched: Vec::with_capacity(touches.len()),
            first_claim: state.claims.len(),
            state,
            committed: false,
        };
        for &id in touches {
            // Record the value this touch replaces before the first mutation of the resource, so
            // the rollback stays exact. A second touch of the same resource changes nothing it
            // has not already recorded.
            if !batch.touched.iter().any(|(seen, _)| *seen == id) {
                let prior = batch.state.resources.get(&id).map(|entry| entry.last_use);
                if let Some(prior) = prior {
                    batch.touched.push((id, prior));
                }
            }
            let _ = touch_locked(&mut batch.state, id, queue, value);
        }
        for &(va, len) in claims {
            batch.state.claims.push(Claim {
                submission,
                queue,
                value,
                va,
                len,
            });
        }
        batch
    }

    /// The resource's last use per queue, or `None` for an unknown resource.
    pub fn last_use(&self, id: ResourceId) -> Option<Values> {
        self.lock().resources.get(&id).map(|entry| entry.last_use)
    }

    /// Whether every queue has passed the resource's last use. An unknown resource is never
    /// idle.
    pub fn is_idle(&self, id: ResourceId, completed: &Values) -> bool {
        self.lock()
            .resources
            .get(&id)
            .is_some_and(|entry| idle(&entry.last_use, completed))
    }

    /// The "copies only at fence boundaries" rule: the resource may change home only when it
    /// is idle. An unknown resource is never idle, so it returns [`GpuError::Busy`] too.
    pub fn may_move(&self, id: ResourceId, completed: &Values) -> Result<(), GpuError> {
        if self.is_idle(id, completed) {
            Ok(())
        } else {
            Err(GpuError::Busy)
        }
    }

    /// Removes the resource and returns its last use per queue, or `None` for an unknown
    /// resource.
    pub fn forget(&self, id: ResourceId) -> Option<Values> {
        self.lock()
            .resources
            .remove(&id)
            .map(|entry| entry.last_use)
    }

    /// Declares that `submission` may write `[va, va + len)` and is signalled at `value` on
    /// `queue`.
    pub fn claim(&self, submission: u64, queue: QueueKind, value: u64, va: u64, len: u64) {
        self.lock().claims.push(Claim {
            submission,
            queue,
            value,
            va,
            len,
        });
    }

    /// Whether any unfinished submission declared a write that overlaps `[va, va + len)`.
    /// Adjacent ranges do not overlap, an empty query overlaps nothing, and claims whose queue
    /// has passed them are discarded as it scans.
    pub fn writes_in_flight(&self, va: u64, len: u64, completed: &Values) -> bool {
        if len == 0 {
            return false;
        }
        let end = range_end(va, len);
        let mut state = self.lock();
        let mut in_flight = false;
        state.claims.retain(|claim| {
            if completed[queue_index(claim.queue)] >= claim.value {
                // The queue has passed it, so it can never block again; dropping it here keeps
                // the list bounded over a long session.
                return false;
            }
            if !in_flight && overlaps_claim(claim, va, end) {
                in_flight = true;
                trace!(
                    submission = claim.submission,
                    va, len, "a write is still in flight over the range"
                );
            }
            true
        });
        in_flight
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

/// A submission's declared ledger effects, applied at enqueue acceptance.
///
/// The batch holds the ledger's state lock from [`Ledger::stage`] until it is committed or
/// dropped. A reader therefore sees the whole batch or none of it: an enqueue that never reaches
/// the submit thread rolls the batch back under the same lock, and a reader racing that enqueue
/// blocks until the outcome is known.
pub(crate) struct StagedBatch<'a> {
    state: MutexGuard<'a, State>,
    /// Every touched resource with the value the batch replaced, once per resource.
    touched: Vec<(ResourceId, Values)>,
    /// Where the batch's first claim starts; dropping truncates back to it.
    first_claim: usize,
    committed: bool,
}

impl StagedBatch<'_> {
    /// Publishes the batch. Dropping it without this restores everything it staged.
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for StagedBatch<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // The state lock has been held since staging, so no other writer or reader of the state
        // can have intervened: the saved values and the claim count are exactly what this batch
        // replaced, and truncating keeps every earlier accepted claim.
        self.state.claims.truncate(self.first_claim);
        for (id, last_use) in self.touched.drain(..) {
            if let Some(entry) = self.state.resources.get_mut(&id) {
                entry.last_use = last_use;
            }
        }
    }
}

/// An object that may be retired: dropped only after every queue has passed its last use.
///
/// Every `Send` type is retirable; retirement never touches the object except to drop it.
pub trait Retire: Send {}

impl<T: Send> Retire for T {}

struct Retired {
    #[expect(
        dead_code,
        reason = "the field is never read; dropping it runs the object's Drop"
    )]
    object: Box<dyn Retire>,
    last_use: Values,
}

/// Objects waiting for every queue to pass their last use, scanned in retirement order.
pub struct Retirement {
    pending: Mutex<VecDeque<Retired>>,
}

impl Retirement {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
        }
    }

    /// Queues `object` for dropping once every queue has passed `last_use`.
    pub fn retire(&self, object: Box<dyn Retire>, last_use: Values) {
        self.lock().push_back(Retired { object, last_use });
    }

    /// Drops every due object in retirement order and returns how many it dropped.
    ///
    /// The objects are moved out under the lock and dropped after it is released, so an
    /// object's `Drop` may call back into this `Retirement` without deadlocking.
    pub fn collect(&self, completed: &Values) -> usize {
        let due: Vec<Retired> = {
            let mut pending = self.lock();
            let mut due = Vec::new();
            let mut kept = VecDeque::with_capacity(pending.len());
            while let Some(retired) = pending.pop_front() {
                if idle(&retired.last_use, completed) {
                    due.push(retired);
                } else {
                    kept.push_back(retired);
                }
            }
            *pending = kept;
            due
        };
        let count = due.len();
        drop(due);
        count
    }

    /// Forgets every retired object without dropping it. Device removal leaves the GPU's state
    /// unknown, so teardown leaks instead of freeing.
    pub fn leak_all(&self) {
        let pending = std::mem::take(&mut *self.lock());
        for retired in pending {
            std::mem::forget(retired);
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Retired>> {
        match self.pending.lock() {
            Ok(pending) => pending,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Default for Retirement {
    fn default() -> Self {
        Self::new()
    }
}

fn queue_index(queue: QueueKind) -> usize {
    queue as usize
}

/// Applies one touch under the state lock and returns the value it replaced, or `None` for an
/// unknown resource, which is ignored with a warning.
fn touch_locked(state: &mut State, id: ResourceId, queue: QueueKind, value: u64) -> Option<Values> {
    match state.resources.get_mut(&id) {
        Some(entry) => {
            let prior = entry.last_use;
            let last_use = &mut entry.last_use[queue_index(queue)];
            *last_use = (*last_use).max(value);
            Some(prior)
        }
        None => {
            warn!(
                resource = id.0,
                queue = ?queue,
                value,
                "touched an unknown resource"
            );
            None
        }
    }
}

fn idle(last_use: &Values, completed: &Values) -> bool {
    last_use
        .iter()
        .zip(completed)
        .all(|(last_use, completed)| completed >= last_use)
}

/// The end of a range, saturated at the top of the address space when it would overflow.
fn range_end(va: u64, len: u64) -> u64 {
    va.saturating_add(len)
}

fn overlaps_claim(claim: &Claim, va: u64, end: u64) -> bool {
    claim.va < end && va < range_end(claim.va, claim.len)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    struct Counted {
        id: u32,
        drops: Arc<AtomicUsize>,
        order: Arc<Mutex<Vec<u32>>>,
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
            lock(&self.order).push(self.id);
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[test]
    fn touch_keeps_the_latest_value_per_queue() {
        let ledger = Ledger::new();
        let id = ledger.register(Home::Vram, 0x1000);
        ledger.touch(id, QueueKind::Direct, 5);
        ledger.touch(id, QueueKind::Direct, 3);
        ledger.touch(id, QueueKind::Copy, 9);
        assert_eq!(ledger.last_use(id), Some([5, 0, 9]));
    }

    #[test]
    fn idle_needs_every_queue_past_its_last_use() {
        let ledger = Ledger::new();
        let id = ledger.register(Home::Vram, 0x1000);
        ledger.touch(id, QueueKind::Direct, 5);
        ledger.touch(id, QueueKind::Copy, 9);
        assert!(!ledger.is_idle(id, &[5, 0, 8]));
        assert!(ledger.is_idle(id, &[5, 0, 9]));
        assert!(matches!(
            ledger.may_move(id, &[5, 0, 8]),
            Err(GpuError::Busy)
        ));
        assert!(ledger.may_move(id, &[5, 0, 9]).is_ok());
    }

    #[test]
    fn retirement_drops_in_order_only_when_due() {
        let retirement = Retirement::new();
        let drops: Vec<Arc<AtomicUsize>> = (0..3).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        let order = Arc::new(Mutex::new(Vec::new()));
        for (index, count) in drops.iter().enumerate() {
            let last_use = match index {
                0 | 2 => [1, 0, 0],
                _ => [0, 2, 0],
            };
            retirement.retire(
                Box::new(Counted {
                    id: index as u32 + 1,
                    drops: Arc::clone(count),
                    order: Arc::clone(&order),
                }),
                last_use,
            );
        }

        assert_eq!(retirement.collect(&[1, 0, 0]), 2);
        assert_eq!(drops[0].load(Ordering::SeqCst), 1);
        assert_eq!(drops[1].load(Ordering::SeqCst), 0);
        assert_eq!(drops[2].load(Ordering::SeqCst), 1);
        assert_eq!(*lock(&order), [1, 3]);

        assert_eq!(retirement.collect(&[1, 2, 0]), 1);
        assert_eq!(drops[1].load(Ordering::SeqCst), 1);
        assert_eq!(*lock(&order), [1, 3, 2]);
        assert_eq!(retirement.collect(&[u64::MAX; QUEUES]), 0);
    }

    #[test]
    fn leak_all_drops_nothing() {
        let retirement = Retirement::new();
        let drops: Vec<Arc<AtomicUsize>> = (0..3).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        let order = Arc::new(Mutex::new(Vec::new()));
        for (index, count) in drops.iter().enumerate() {
            retirement.retire(
                Box::new(Counted {
                    id: index as u32 + 1,
                    drops: Arc::clone(count),
                    order: Arc::clone(&order),
                }),
                [1, 0, 0],
            );
        }

        retirement.leak_all();

        for count in &drops {
            assert_eq!(count.load(Ordering::SeqCst), 0);
        }
        assert_eq!(retirement.collect(&[u64::MAX; QUEUES]), 0);
        assert!(lock(&order).is_empty());
    }

    #[test]
    fn claims_report_writes_in_flight_until_done() {
        let ledger = Ledger::new();
        ledger.claim(7, QueueKind::Compute, 4, 0x1000, 0x100);

        assert!(ledger.writes_in_flight(0x10f0, 0x20, &[0, 3, 0]));
        assert!(ledger.writes_in_flight(0x0ff0, 0x20, &[0, 3, 0]));
        assert!(!ledger.writes_in_flight(0x1100, 0x10, &[0, 3, 0]));
        assert!(!ledger.writes_in_flight(0x0f00, 0x100, &[0, 3, 0]));
        assert!(!ledger.writes_in_flight(0x10f0, 0x20, &[0, 4, 0]));
    }

    #[test]
    fn an_unknown_resource_is_never_idle() {
        let ledger = Ledger::new();
        let unknown = ResourceId(u64::MAX);
        assert_eq!(ledger.last_use(unknown), None);
        assert!(!ledger.is_idle(unknown, &[u64::MAX; QUEUES]));
        assert!(matches!(
            ledger.may_move(unknown, &[u64::MAX; QUEUES]),
            Err(GpuError::Busy)
        ));
        assert_eq!(ledger.forget(unknown), None);
        ledger.touch(unknown, QueueKind::Direct, 3);
        assert_eq!(ledger.last_use(unknown), None);
    }

    #[test]
    fn a_dropped_object_may_reenter_retirement() {
        struct Reentrant {
            retirement: Arc<Retirement>,
            collected: Arc<AtomicUsize>,
        }

        impl Drop for Reentrant {
            fn drop(&mut self) {
                self.collected.fetch_add(
                    self.retirement.collect(&[u64::MAX; QUEUES]),
                    Ordering::SeqCst,
                );
            }
        }

        let retirement = Arc::new(Retirement::new());
        let collected = Arc::new(AtomicUsize::new(0));
        retirement.retire(
            Box::new(Reentrant {
                retirement: Arc::clone(&retirement),
                collected: Arc::clone(&collected),
            }),
            [0; QUEUES],
        );
        assert_eq!(retirement.collect(&[u64::MAX; QUEUES]), 1);
        assert_eq!(collected.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ledger_is_shareable() {
        assert_send_sync::<Ledger>();
        assert_send_sync::<Retirement>();
    }
}
