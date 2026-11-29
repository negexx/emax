//! Record workers: each job runs on one of a fixed pool of threads, takes an allocator and a
//! command list from its kind's pool, closes the list, and hands both back.
//!
//! An [`Allocator`] returns to its pool from its `Drop` and from nowhere else, so the spine's
//! `Retirement` can hold it until every queue has passed the fence that covers its list. A pair
//! is reset when it is next acquired, on a record worker, never on the title's thread, and a
//! job that fails or panics sends its error back and its pair to the pool without a poisoned
//! worker or a lost later job.

use std::any::Any;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use tracing::error;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_DIRECT, ID3D12CommandAllocator, ID3D12Device,
    ID3D12GraphicsCommandList, ID3D12PipelineState,
};

use crate::device::GpuDevice;
use crate::error::GpuError;
use crate::ownership::{QueueKind, Retire};

/// The workers' thread names, with their index appended, and the name a failed worker pool
/// reports itself under.
const THREAD_NAME: &str = "emax-gpu-record";

/// One recording job, run against a list the worker owns.
type Job = Box<dyn FnOnce(&ID3D12GraphicsCommandList) -> Result<(), GpuError> + Send>;

/// What a worker sends back: a closed list with the allocator that must outlive its execution,
/// or the error that replaced both.
type Outcome = Result<(ID3D12GraphicsCommandList, Allocator), GpuError>;

/// The identity of the recorder that made a [`Recorded`]. A submission accepts only lists its own
/// spine's recorder made, so a recording cannot execute on another spine's queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecorderIdentity(u64);

impl RecorderIdentity {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Closes command lists on a fixed pool of threads.
pub struct Recorder {
    identity: RecorderIdentity,
    jobs: Mutex<Option<Sender<Request>>>,
    workers: Vec<JoinHandle<()>>,
    /// The pools the workers take allocator and list pairs from. Kept here only so a test can
    /// see a pair return after a failed or panicking job.
    #[cfg(feature = "test-memory")]
    pools: Arc<Pools>,
}

impl Recorder {
    /// Starts `workers` threads named `emax-gpu-record-{k}`. A zero becomes one worker, so no
    /// recording can be left waiting for a thread that does not exist.
    pub fn new(dev: &GpuDevice, workers: usize) -> Result<Self, GpuError> {
        let workers = workers.max(1);
        let pools = Arc::new(Pools::new(&dev.device));
        let (sender, receiver) = mpsc::channel();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let receiver = Arc::clone(&receiver);
            let pools = Arc::clone(&pools);
            let spawned = thread::Builder::new()
                .name(format!("{THREAD_NAME}-{index}"))
                .spawn(move || work(&receiver, &pools));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(cause) => {
                    error!(worker = index, %cause, "a record worker could not start");
                    drop(sender);
                    for handle in handles {
                        let _ = handle.join();
                    }
                    return Err(GpuError::SpineThread(THREAD_NAME));
                }
            }
        }
        Ok(Self {
            identity: RecorderIdentity::next(),
            jobs: Mutex::new(Some(sender)),
            workers: handles,
            #[cfg(feature = "test-memory")]
            pools,
        })
    }

    /// Queues a job and returns the handle that waits for it. The job runs on a worker, never on
    /// the caller's thread.
    pub fn record(&self, queue: QueueKind, job: Job) -> Recorded {
        self.enqueue(queue, None, job)
    }

    /// Queues a job that must keep `hold` alive until the queue has passed its fence. The hold
    /// travels with the request to the worker and, on success, with the allocator the spine
    /// retires; every failure path releases it only once the worker is done.
    pub(crate) fn record_holding(
        &self,
        queue: QueueKind,
        hold: Box<dyn Retire>,
        job: Job,
    ) -> Recorded {
        self.enqueue(queue, Some(hold), job)
    }

    fn enqueue(&self, queue: QueueKind, hold: Option<Box<dyn Retire>>, job: Job) -> Recorded {
        let (reply, outcome) = mpsc::channel();
        let request = Request {
            queue,
            hold,
            job,
            reply,
        };
        let unsent = match self.lock_jobs().as_ref() {
            Some(jobs) => jobs.send(request).err().map(|error| error.0),
            None => Some(request),
        };
        match unsent {
            Some(request) => {
                // The request never reached a worker, so nothing can execute its job or hold.
                drop(request);
                failed(queue, GpuError::SpineThread(THREAD_NAME), self.identity)
            }
            None => Recorded {
                queue,
                identity: self.identity,
                outcome: OutcomeSlot::Pending(outcome),
            },
        }
    }

    /// Test hook: closes the job queue, so this recorder's workers exit and every recording made
    /// afterwards is a request that never reaches one.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn disconnect_jobs_for_test(&self) {
        let _ = self.lock_jobs().take();
    }

    /// Test hook: how many allocator and list pairs wait in `kind`'s pool.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn free_pairs(&self, kind: QueueKind) -> usize {
        self.pools.for_kind(kind).free_len()
    }

    fn lock_jobs(&self) -> MutexGuard<'_, Option<Sender<Request>>> {
        match self.jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Closing the job queue is what tells the workers to exit.
        if let Ok(jobs) = self.jobs.get_mut() {
            jobs.take();
        }
        for (index, worker) in self.workers.drain(..).enumerate() {
            if worker.join().is_err() {
                error!(worker = index, "a record worker panicked");
            }
        }
    }
}

/// One recording in flight: the closed list and its allocator, or the error that replaced them.
pub struct Recorded {
    queue: QueueKind,
    identity: RecorderIdentity,
    outcome: OutcomeSlot,
}

enum OutcomeSlot {
    Pending(Receiver<Outcome>),
    Failed(GpuError),
}

/// The `Recorded` for a request that never reached a worker. It keeps the caller's queue, so a
/// later queue check can still name the intended queue.
fn failed(queue: QueueKind, error: GpuError, identity: RecorderIdentity) -> Recorded {
    Recorded {
        queue,
        identity,
        outcome: OutcomeSlot::Failed(error),
    }
}

impl Recorded {
    /// The queue this recording was made for. Fixed at record time and readable without waiting
    /// for the worker.
    pub(crate) fn queue_kind(&self) -> QueueKind {
        self.queue
    }

    /// Whether this recording came from `recorder`'s workers.
    pub(crate) fn came_from(&self, recorder: &Recorder) -> bool {
        self.identity == recorder.identity
    }

    /// Waits for the job to close its list. A job that returns `Err` or panics becomes
    /// [`GpuError::Record`] with the job's own message, and its allocator goes back to its pool
    /// unused.
    pub(crate) fn wait(self) -> Result<(ID3D12GraphicsCommandList, Allocator), GpuError> {
        match self.outcome {
            OutcomeSlot::Pending(outcome) => outcome
                .recv()
                .unwrap_or_else(|_| Err(GpuError::SpineThread(THREAD_NAME))),
            OutcomeSlot::Failed(err) => Err(err),
        }
    }
}

struct Request {
    queue: QueueKind,
    /// What must stay alive until the queue has passed the recording's fence, if anything.
    hold: Option<Box<dyn Retire>>,
    job: Job,
    reply: Sender<Outcome>,
}

/// Allocator and list pairs, one pool per command-list type.
struct Pools {
    direct: Arc<Pool>,
    compute: Arc<Pool>,
    copy: Arc<Pool>,
}

impl Pools {
    fn new(device: &ID3D12Device) -> Self {
        Self {
            direct: Arc::new(Pool::new(device.clone(), D3D12_COMMAND_LIST_TYPE_DIRECT)),
            compute: Arc::new(Pool::new(device.clone(), D3D12_COMMAND_LIST_TYPE_COMPUTE)),
            copy: Arc::new(Pool::new(device.clone(), D3D12_COMMAND_LIST_TYPE_COPY)),
        }
    }

    fn for_kind(&self, kind: QueueKind) -> &Arc<Pool> {
        match kind {
            QueueKind::Direct => &self.direct,
            QueueKind::Compute => &self.compute,
            QueueKind::Copy => &self.copy,
        }
    }
}

struct Pieces {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
}

struct Pool {
    device: ID3D12Device,
    list_type: D3D12_COMMAND_LIST_TYPE,
    free: Mutex<Vec<Pieces>>,
}

impl Pool {
    fn new(device: ID3D12Device, list_type: D3D12_COMMAND_LIST_TYPE) -> Self {
        Self {
            device,
            list_type,
            free: Mutex::new(Vec::new()),
        }
    }

    /// A fresh pair from this pool, reset and in the recording state. It comes back only through
    /// its [`Allocator`]'s `Drop`.
    fn acquire(self: &Arc<Self>) -> Result<Allocator, GpuError> {
        let reused = self.lock_free().pop();
        let pieces = match reused {
            Some(pieces) => {
                reset(&pieces)?;
                pieces
            }
            None => self.create()?,
        };
        Ok(Allocator {
            pieces: ManuallyDrop::new(pieces),
            pool: Arc::clone(self),
            hold: None,
        })
    }

    fn give_back(&self, pieces: Pieces) {
        self.lock_free().push(pieces);
    }

    #[cfg(feature = "test-memory")]
    fn free_len(&self) -> usize {
        self.lock_free().len()
    }

    fn create(&self) -> Result<Pieces, GpuError> {
        // SAFETY: the device is live and the list type is a plain value.
        let allocator: ID3D12CommandAllocator =
            unsafe { self.device.CreateCommandAllocator(self.list_type) }.map_err(|cause| {
                GpuError::Record(format!("creating a command allocator failed: {cause}"))
            })?;
        // SAFETY: the allocator is live and matches the list type; the list starts with no
        // pipeline state bound.
        let list: ID3D12GraphicsCommandList = unsafe {
            self.device.CreateCommandList(
                0,
                self.list_type,
                &allocator,
                None::<&ID3D12PipelineState>,
            )
        }
        .map_err(|cause| GpuError::Record(format!("creating a command list failed: {cause}")))?;
        Ok(Pieces { allocator, list })
    }

    fn lock_free(&self) -> MutexGuard<'_, Vec<Pieces>> {
        match self.free.lock() {
            Ok(free) => free,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Resets a pair for reuse. Only called on a worker, for a pair no queue can still be using.
fn reset(pieces: &Pieces) -> Result<(), GpuError> {
    // SAFETY: a pair is reset only after its `Allocator` has dropped, and the owner contract on
    // `Allocator` is that whoever holds one drops it only once every queue has passed the fence
    // covering its last list. So no command list recorded with this allocator is pending or
    // executing when this runs.
    unsafe { pieces.allocator.Reset() }.map_err(|cause| {
        GpuError::Record(format!("resetting a command allocator failed: {cause}"))
    })?;
    // SAFETY: the allocator is reset above, and only the worker that acquired the pair touches
    // its list until it is handed back.
    unsafe {
        pieces
            .list
            .Reset(&pieces.allocator, None::<&ID3D12PipelineState>)
    }
    .map_err(|cause| GpuError::Record(format!("resetting a command list failed: {cause}")))
}

/// An allocator and its list, owned by a [`Pool`] until this value drops.
pub(crate) struct Allocator {
    pieces: ManuallyDrop<Pieces>,
    pool: Arc<Pool>,
    /// What must outlive the queue's use of the list, released when this allocator retires.
    hold: Option<Box<dyn Retire>>,
}

impl Allocator {
    pub(crate) fn list(&self) -> &ID3D12GraphicsCommandList {
        &self.pieces.list
    }
}

impl Drop for Allocator {
    fn drop(&mut self) {
        // SAFETY: `pieces` is taken exactly once, here; nothing reads the field afterwards.
        let pieces = unsafe { ManuallyDrop::take(&mut self.pieces) };
        self.pool.give_back(pieces);
    }
}

fn work(receiver: &Mutex<Receiver<Request>>, pools: &Pools) {
    loop {
        let received = {
            let receiver = match receiver.lock() {
                Ok(receiver) => receiver,
                Err(poisoned) => poisoned.into_inner(),
            };
            receiver.recv()
        };
        let Ok(request) = received else {
            // Every sender is gone, which means `Recorder` is shutting down.
            return;
        };
        run(request, pools);
    }
}

fn run(request: Request, pools: &Pools) {
    let Request {
        queue,
        hold,
        job,
        reply,
    } = request;
    let mut allocator = match pools.for_kind(queue).acquire() {
        Ok(allocator) => allocator,
        Err(err) => {
            // The hold never reached a list, and this worker is the only thing that could have
            // used it, so it releases here.
            let _ = reply.send(Err(err));
            return;
        }
    };
    let list = allocator.list().clone();
    // The job is never reused after a panic and its pair is reset before it is handed out
    // again, so nothing a panic leaves half-done can cross this boundary.
    let recorded = catch_unwind(AssertUnwindSafe(|| job(&list)));
    // Closed exactly once, whatever the job did: a list left in the recording state keeps its
    // allocator from being reset, so a failed or panicking job still gets its pair back.
    // SAFETY: the list is in the recording state, and only this worker has touched it.
    let closed = unsafe { list.Close() };
    let outcome = match recorded {
        Ok(Ok(())) => match closed {
            Ok(()) => {
                // The hold travels with the allocator: the spine retires it against the fence
                // covering this list, and only then may it drop.
                allocator.hold = hold;
                Ok((list, allocator))
            }
            Err(cause) => Err(GpuError::Record(format!(
                "closing the command list failed: {cause}"
            ))),
        },
        Ok(Err(GpuError::Record(message))) => Err(GpuError::Record(message)),
        Ok(Err(cause)) => Err(GpuError::Record(cause.to_string())),
        Err(payload) => {
            let message = panic_message(&*payload);
            error!(queue = ?queue, %message, "a recording job panicked");
            Err(GpuError::Record(message))
        }
    };
    // A failed outcome drops the hold here, after the job and the list are done: no GPU
    // execution can reach the window it held.
    let _ = reply.send(outcome);
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "the job panicked with a non-string payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_queue_kind_and_origin() {
        for queue in [QueueKind::Direct, QueueKind::Compute, QueueKind::Copy] {
            let origin = RecorderIdentity::next();
            let (_reply, outcome) = mpsc::channel();
            let pending = Recorded {
                queue,
                identity: origin,
                outcome: OutcomeSlot::Pending(outcome),
            };
            assert_eq!(
                pending.queue_kind(),
                queue,
                "a pending recording must report the queue it was recorded for"
            );

            let failure = failed(queue, GpuError::SpineThread(THREAD_NAME), origin);
            assert_eq!(
                failure.queue_kind(),
                queue,
                "an already-failed recording must keep its queue, never a default kind"
            );
            assert_eq!(
                failure.identity, origin,
                "a failed recording must keep the recorder that made it"
            );
        }
    }

    #[test]
    fn recorder_identities_are_unique() {
        let first = RecorderIdentity::next();
        let second = RecorderIdentity::next();
        assert_ne!(first, second, "two recorders must never share an identity");
    }
}
