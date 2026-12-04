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
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE,
    D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_RESOURCE_BARRIER, D3D12_TEXTURE_COPY_LOCATION, ID3D12CommandAllocator, ID3D12Device,
    ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
};
use windows::core::Interface;

use crate::device::GpuDevice;
use crate::error::GpuError;
use crate::ownership::{QueueKind, Retire};

/// The workers' thread names, with their index appended, and the name a failed worker pool
/// reports itself under.
const THREAD_NAME: &str = "emax-gpu-record";

/// The recording surface one job is given: a borrow of its worker's command list for exactly the
/// length of the call.
///
/// It is not `Clone`, has no public constructor and no `Deref`, so a job cannot keep it, clone it
/// or name the list again; the worker itself closes the list. Each method keeps the name and
/// arguments of the `ID3D12GraphicsCommandList` call it wraps.
///
/// A job receives it by reference, so it cannot move it out:
///
/// ```compile_fail,E0507
/// use emax_gpu::submit::CommandRecorder;
///
/// fn keep<'a>(recorder: &'a CommandRecorder<'a>) -> CommandRecorder<'a> {
///     *recorder
/// }
/// ```
pub struct CommandRecorder<'a> {
    list: &'a ID3D12GraphicsCommandList,
}

#[allow(non_snake_case)]
impl<'a> CommandRecorder<'a> {
    fn new(list: &'a ID3D12GraphicsCommandList) -> Self {
        Self { list }
    }

    /// Copies a region of a buffer to another buffer, like
    /// `ID3D12GraphicsCommandList::CopyBufferRegion`.
    ///
    /// # Safety
    ///
    /// The list must be recording; `dst` and `src` must be live resources covering
    /// `dst_offset + bytes` and `src_offset + bytes` bytes, in the states the recorded copy
    /// needs.
    pub unsafe fn CopyBufferRegion(
        &self,
        dst: &ID3D12Resource,
        dst_offset: u64,
        src: &ID3D12Resource,
        src_offset: u64,
        bytes: u64,
    ) {
        // SAFETY: the caller promises the list is recording and both resources and their ranges
        // are live and copyable.
        unsafe {
            self.list
                .CopyBufferRegion(dst, dst_offset, src, src_offset, bytes)
        }
    }

    /// Sets resource barriers, like `ID3D12GraphicsCommandList::ResourceBarrier`.
    ///
    /// # Safety
    ///
    /// The list must be recording, and every barrier must name a live resource moving from the
    /// state it is in to the state the recorded work next needs.
    pub unsafe fn ResourceBarrier(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        // SAFETY: the caller promises the list is recording and every barrier is valid.
        unsafe { self.list.ResourceBarrier(barriers) }
    }

    /// Clears a render target view, like `ID3D12GraphicsCommandList::ClearRenderTargetView`.
    ///
    /// # Safety
    ///
    /// The list must be recording, and `rtv` must name a live descriptor for a resource in the
    /// render-target state; `color` and `rects` must live for the call.
    pub unsafe fn ClearRenderTargetView(
        &self,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        color: &[f32; 4],
        rects: Option<&[RECT]>,
    ) {
        // SAFETY: the caller promises the list is recording, the view and resource are live and
        // in the render-target state, and both argument slices outlive the call.
        unsafe { self.list.ClearRenderTargetView(rtv, color, rects) }
    }

    /// Copies a texture region, like `ID3D12GraphicsCommandList::CopyTextureRegion`.
    ///
    /// # Safety
    ///
    /// The list must be recording; both locations, the resources they name and `src_box` must be
    /// live for the call, and those resources must be in the states the copy needs.
    pub unsafe fn CopyTextureRegion(
        &self,
        dst: &D3D12_TEXTURE_COPY_LOCATION,
        dst_x: u32,
        dst_y: u32,
        dst_z: u32,
        src: &D3D12_TEXTURE_COPY_LOCATION,
        src_box: Option<&D3D12_BOX>,
    ) {
        let src_box = src_box.map(|src_box| src_box as *const D3D12_BOX);
        // SAFETY: the caller promises the list is recording and every location, resource and box
        // is live and in the state the copy needs.
        unsafe {
            self.list
                .CopyTextureRegion(dst, dst_x, dst_y, dst_z, src, src_box)
        }
    }
}

/// One recording job, run against a list the worker owns.
type Job = Box<dyn FnOnce(&CommandRecorder<'_>) -> Result<(), GpuError> + Send>;

/// What a worker sends back: a closed list with the allocator that must outlive its execution,
/// or the error that replaced both.
type Outcome = Result<(ID3D12GraphicsCommandList, Allocator), GpuError>;

/// The identity of the recorder that made a [`Recorded`]. A managed window recording is accepted
/// only by its originating spine, so a window's buffer cannot execute on another spine's queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecorderIdentity(u64);

impl RecorderIdentity {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The device a [`Recorder`] was created on, as the raw `ID3D12Device` pointer.
///
/// This is pointer identity, not an adapter or LUID: a command list is tied to the exact
/// `ID3D12Device` object that created it. While both devices are alive, the D3D12 runtime
/// returns one device object per adapter, so equal values mean the same device and unequal
/// values mean distinct devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceId(usize);

impl DeviceId {
    fn of(device: &ID3D12Device) -> Self {
        Self(device.as_raw() as usize)
    }
}

/// Closes command lists on a fixed pool of threads.
pub struct Recorder {
    identity: RecorderIdentity,
    device: DeviceId,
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
        let device = DeviceId::of(&dev.device);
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
            device,
            jobs: Mutex::new(Some(sender)),
            workers: handles,
            #[cfg(feature = "test-memory")]
            pools,
        })
    }

    /// Queues an ordinary job and returns the handle that waits for it. The job runs on a worker,
    /// never on the caller's thread. Any spine created on the same device may execute the
    /// recording.
    ///
    /// The job receives a [`CommandRecorder`], never the worker's `ID3D12GraphicsCommandList`, so
    /// it cannot keep or clone the list.
    ///
    /// ```compile_fail,E0308
    /// use emax_gpu::ownership::QueueKind;
    /// use emax_gpu::submit::Recorder;
    /// use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;
    ///
    /// fn keep(_: &ID3D12GraphicsCommandList) {}
    ///
    /// fn job_keeps_the_list(recorder: &Recorder) {
    ///     recorder.record(QueueKind::Direct, Box::new(|list| {
    ///         keep(list);
    ///         Ok(())
    ///     }));
    /// }
    /// ```
    pub fn record(&self, queue: QueueKind, job: Job) -> Recorded {
        self.enqueue(queue, None, false, job)
    }

    /// Queues a managed job that must keep `hold` alive until the queue has passed its fence. The
    /// hold travels with the request to the worker and, on success, with the allocator the spine
    /// retires; every failure path releases it only once the worker is done.
    ///
    /// The recording is managed: only the spine whose recorder made it may execute it, because
    /// `hold` carries a window placed on this device.
    pub(crate) fn record_holding(
        &self,
        queue: QueueKind,
        hold: Box<dyn Retire>,
        job: Job,
    ) -> Recorded {
        self.enqueue(queue, Some(hold), true, job)
    }

    fn enqueue(
        &self,
        queue: QueueKind,
        hold: Option<Box<dyn Retire>>,
        managed: bool,
        job: Job,
    ) -> Recorded {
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
                failed(
                    queue,
                    GpuError::SpineThread(THREAD_NAME),
                    self.identity,
                    self.device,
                    managed,
                )
            }
            None => Recorded {
                queue,
                identity: self.identity,
                device: self.device,
                managed,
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

    /// Test hook: the device identity every recording this recorder makes carries.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn device_id_for_test(&self) -> usize {
        self.device.0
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
    device: DeviceId,
    /// Whether the recording holds a managed window. A managed recording is accepted only by
    /// its originating spine; an ordinary one by any spine on its device.
    managed: bool,
    outcome: OutcomeSlot,
}

enum OutcomeSlot {
    Pending(Receiver<Outcome>),
    Failed(GpuError),
}

/// The `Recorded` for a request that never reached a worker. It keeps the caller's queue, so a
/// later queue check can still name the intended queue.
fn failed(
    queue: QueueKind,
    error: GpuError,
    identity: RecorderIdentity,
    device: DeviceId,
    managed: bool,
) -> Recorded {
    Recorded {
        queue,
        identity,
        device,
        managed,
        outcome: OutcomeSlot::Failed(error),
    }
}

impl Recorded {
    /// The queue this recording was made for. Fixed at record time and readable without waiting
    /// for the worker.
    pub(crate) fn queue_kind(&self) -> QueueKind {
        self.queue
    }

    /// Whether this recording may run on a spine whose recorder is `host`, or the error that
    /// rejects it.
    ///
    /// A managed window recording belongs to the spine whose recorder made it: its buffer is
    /// placed on that spine's device, so another spine must refuse it even when it runs on the
    /// same device. An ordinary recording belongs to its device: any recorder created on that
    /// device admits it, because its list was made by the same device object.
    pub(crate) fn admission(&self, host: &Recorder) -> Result<(), GpuError> {
        self.admitted_by(host.identity, host.device)
    }

    /// The decision behind [`Recorded::admission`], split out so tests can fake device ids.
    fn admitted_by(
        &self,
        host_identity: RecorderIdentity,
        host_device: DeviceId,
    ) -> Result<(), GpuError> {
        if self.managed {
            if self.identity == host_identity {
                Ok(())
            } else {
                Err(GpuError::WindowRecordingMismatch)
            }
        } else if self.device == host_device {
            Ok(())
        } else {
            Err(GpuError::RecordingDeviceMismatch)
        }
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
    // SAFETY: a pair is reset only after its `Allocator` has dropped, and `Allocator`'s owner
    // contract is that whoever holds one drops it only once every queue has passed the fence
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
///
/// Owner contract: a holder drops it only after every queue has passed the fence covering the
/// last list recorded with it. The spine establishes that by retiring it against the submission's
/// private value in `execute` step 2, before any queue operation runs.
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
    let recorder = CommandRecorder::new(&list);
    // The job is never reused after a panic and its pair is reset before it is handed out
    // again, so nothing a panic leaves half-done can cross this boundary.
    let recorded = catch_unwind(AssertUnwindSafe(|| job(&recorder)));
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
            let device = DeviceId(7);
            let (_reply, outcome) = mpsc::channel();
            let pending = Recorded {
                queue,
                identity: origin,
                device,
                managed: false,
                outcome: OutcomeSlot::Pending(outcome),
            };
            assert_eq!(
                pending.queue_kind(),
                queue,
                "a pending recording must report the queue it was recorded for"
            );

            for managed in [false, true] {
                let failure = failed(
                    queue,
                    GpuError::SpineThread(THREAD_NAME),
                    origin,
                    device,
                    managed,
                );
                assert_eq!(
                    failure.queue_kind(),
                    queue,
                    "an already-failed recording must keep its queue, never a default kind"
                );
                assert_eq!(
                    failure.identity, origin,
                    "a failed recording must keep the recorder that made it"
                );
                assert_eq!(
                    failure.device, device,
                    "a failed recording must keep the recorder's device"
                );
                assert_eq!(
                    failure.managed, managed,
                    "a failed recording must keep whether it was managed"
                );
            }
        }
    }

    fn recorded(
        queue: QueueKind,
        identity: RecorderIdentity,
        device: DeviceId,
        managed: bool,
    ) -> Recorded {
        let (_reply, outcome) = mpsc::channel();
        Recorded {
            queue,
            identity,
            device,
            managed,
            outcome: OutcomeSlot::Pending(outcome),
        }
    }

    #[test]
    fn ordinary_recording_is_admitted_by_another_recorder_on_the_same_device() {
        let recording = recorded(
            QueueKind::Direct,
            RecorderIdentity::next(),
            DeviceId(7),
            false,
        );
        assert!(
            recording
                .admitted_by(RecorderIdentity::next(), DeviceId(7))
                .is_ok(),
            "an ordinary recording from another recorder on the same device must be admitted"
        );
    }

    #[test]
    fn ordinary_recording_from_another_device_is_rejected() {
        let recording = recorded(
            QueueKind::Direct,
            RecorderIdentity::next(),
            DeviceId(7),
            false,
        );
        match recording.admitted_by(RecorderIdentity::next(), DeviceId(8)) {
            Err(GpuError::RecordingDeviceMismatch) => {}
            other => panic!(
                "a cross-device ordinary recording must fail with RecordingDeviceMismatch, got \
                 {other:?}"
            ),
        }
    }

    #[test]
    fn managed_recording_requires_its_originating_recorder() {
        let identity = RecorderIdentity::next();
        let recording = recorded(QueueKind::Direct, identity, DeviceId(7), true);
        assert!(
            recording.admitted_by(identity, DeviceId(7)).is_ok(),
            "a managed recording's originating recorder must admit it"
        );
        match recording.admitted_by(RecorderIdentity::next(), DeviceId(7)) {
            Err(GpuError::WindowRecordingMismatch) => {}
            other => {
                panic!("a same-device foreign spine must refuse a managed recording, got {other:?}")
            }
        }
    }

    #[test]
    fn recorder_identities_are_unique() {
        let first = RecorderIdentity::next();
        let second = RecorderIdentity::next();
        assert_ne!(first, second, "two recorders must never share an identity");
    }
}
