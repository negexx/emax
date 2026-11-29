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
use crate::ownership::QueueKind;

/// The workers' thread names, with their index appended, and the name a failed worker pool
/// reports itself under.
const THREAD_NAME: &str = "emax-gpu-record";

/// One recording job, run against a list the worker owns.
type Job = Box<dyn FnOnce(&ID3D12GraphicsCommandList) -> Result<(), GpuError> + Send>;

/// What a worker sends back: a closed list with the allocator that must outlive its execution,
/// or the error that replaced both.
type Outcome = Result<(ID3D12GraphicsCommandList, Allocator), GpuError>;

/// Closes command lists on a fixed pool of threads.
pub struct Recorder {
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
            jobs: Mutex::new(Some(sender)),
            workers: handles,
            #[cfg(feature = "test-memory")]
            pools,
        })
    }

    /// Queues a job and returns the handle that waits for it. The job runs on a worker, never on
    /// the caller's thread.
    pub fn record(&self, queue: QueueKind, job: Job) -> Recorded {
        let (reply, outcome) = mpsc::channel();
        let request = Request { queue, job, reply };
        let sent = self
            .lock_jobs()
            .as_ref()
            .is_some_and(|jobs| jobs.send(request).is_ok());
        if sent {
            Recorded {
                queue,
                outcome: OutcomeSlot::Pending(outcome),
            }
        } else {
            failed(queue, GpuError::SpineThread(THREAD_NAME))
        }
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
    outcome: OutcomeSlot,
}

enum OutcomeSlot {
    Pending(Receiver<Outcome>),
    Failed(GpuError),
}

/// The `Recorded` for a request that never reached a worker. It keeps the caller's queue, so a
/// later queue check can still name the intended queue.
fn failed(queue: QueueKind, error: GpuError) -> Recorded {
    Recorded {
        queue,
        outcome: OutcomeSlot::Failed(error),
    }
}

impl Recorded {
    /// The queue this recording was made for. Fixed at record time and readable without waiting
    /// for the worker.
    pub(crate) fn queue_kind(&self) -> QueueKind {
        self.queue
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
    let Request { queue, job, reply } = request;
    let allocator = match pools.for_kind(queue).acquire() {
        Ok(allocator) => allocator,
        Err(err) => {
            let _ = reply.send(Err(err));
            return;
        }
    };
    let list = allocator.list();
    // The job is never reused after a panic and its pair is reset before it is handed out
    // again, so nothing a panic leaves half-done can cross this boundary.
    let recorded = catch_unwind(AssertUnwindSafe(|| job(list)));
    // Closed exactly once, whatever the job did: a list left in the recording state keeps its
    // allocator from being reset, so a failed or panicking job still gets its pair back.
    // SAFETY: the list is in the recording state, and only this worker has touched it.
    let closed = unsafe { list.Close() };
    let outcome = match recorded {
        Ok(Ok(())) => match closed {
            Ok(()) => {
                let closed = list.clone();
                Ok((closed, allocator))
            }
            Err(cause) => {
                // Return the pair before the caller can observe the failure. The test hook
                // checks the free pool immediately after the reply, so the drop must precede it.
                drop(allocator);
                Err(GpuError::Record(format!(
                    "closing the command list failed: {cause}"
                )))
            }
        },
        Ok(Err(GpuError::Record(message))) => {
            drop(allocator);
            Err(GpuError::Record(message))
        }
        Ok(Err(cause)) => {
            drop(allocator);
            Err(GpuError::Record(cause.to_string()))
        }
        Err(payload) => {
            let message = panic_message(&*payload);
            drop(allocator);
            error!(queue = ?queue, %message, "a recording job panicked");
            Err(GpuError::Record(message))
        }
    };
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
    fn recorded_queue_kind() {
        for queue in [QueueKind::Direct, QueueKind::Compute, QueueKind::Copy] {
            let (_reply, outcome) = mpsc::channel();
            let pending = Recorded {
                queue,
                outcome: OutcomeSlot::Pending(outcome),
            };
            assert_eq!(
                pending.queue_kind(),
                queue,
                "a pending recording must report the queue it was recorded for"
            );

            let failure = failed(queue, GpuError::SpineThread(THREAD_NAME));
            assert_eq!(
                failure.queue_kind(),
                queue,
                "an already-failed recording must keep its queue, never a default kind"
            );
        }
    }
}
