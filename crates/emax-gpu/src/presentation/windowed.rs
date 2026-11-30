//! The opt-in windowed first-frame smoke: 120 generated clears presented through a real DXGI
//! swap chain.
//!
//! The smoke owns a fixed 320×180 window, a two-buffer flip-discard swap chain bound to the
//! spine's direct queue, and one [`ClearTarget`] per back buffer. Each accepted frame records a
//! clear through the same [`submit_clear`] path the offscreen test uses, waits on its ticket,
//! presents from the window's owner thread, and only then counts the frame and calls
//! [`Spine::end_frame`]. The final empty direct submission drains everything `Present` enqueued.
//!
//! The feature-on tests drive the real loop and teardown through [`WindowTarget`] with scripted
//! native results, so they never create a window or need a desktop. Only [`run_first_frame`] and
//! its report/failure types are public under `presentation-smoke`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use emax_core::switches::TestAdapter;
use windows::Win32::Foundation::{
    DXGI_STATUS_OCCLUDED, HINSTANCE, HWND, LPARAM, LRESULT, S_OK, WPARAM,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_STATE_PRESENT, ID3D12CommandQueue, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, IDC_ARROW, IsIconic, LoadCursorW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_SHOW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_CLOSE, WM_QUIT,
    WNDCLASSW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};
use windows::core::{HRESULT, Interface, w};

use crate::device::{GpuDevice, create_device};
use crate::error::GpuError;
use crate::ownership::QueueKind;
use crate::presentation::{ClearTarget, submit_clear};
use crate::submit::{Spine, SpineConfig};

mod dred;
#[cfg(test)]
mod tests;

/// The fixed client format and size the smoke presents.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
/// Two flip-discard buffers, so a present and the next frame overlap in DXGI's queue.
const BUFFERS: u32 = 2;
/// The acceptance target: 120 successful presents.
pub(crate) const FRAMES: u32 = 120;
/// How many accepted frames each colour band holds.
const BAND: u32 = 30;
/// The bounded wait for a render ticket and for the final drain.
const WAIT: Duration = Duration::from_secs(5);

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Set by the window procedure when `WM_CLOSE` arrives. Owned by this module for the lifetime of
/// the smoke process: [`Window::create`] resets it before the window can receive messages, the
/// window's owner thread reads it between frames, and it is never reset while the window lives.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// What the smoke stopped doing when it did not accept all [`FRAMES`] frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstFrameOperation {
    CreateDevice,
    CreateSpine,
    CreateWindow,
    CreateSwapChain,
    CreateRenderTarget,
    QueryBackBuffer,
    Render,
    Present,
    PumpMessages,
    WindowState,
    Drain,
    Validate,
}

/// Why the smoke did not reach 120 accepted frames. A failure always carries the count reached
/// and the operation that stopped it; the HRESULT is available through
/// [`FirstFrameFailure::hresult`] where the native call reported one.
#[derive(Debug, Clone)]
pub enum FirstFrameCause {
    /// The window's close was requested before all 120 frames were presented.
    EarlyClose,
    /// Win32 reported the window minimized between frames; flip-model DXGI does not reliably
    /// report `DXGI_STATUS_OCCLUDED`, so the smoke checks `IsIconic` itself. There is no HRESULT.
    Minimized,
    /// DXGI reported `DXGI_STATUS_OCCLUDED`, which is an incomplete frame, not a success.
    Occluded,
    /// A successful HRESULT other than `S_OK` from `Present`; the frame is incomplete.
    PresentIncomplete(i32),
    /// A failing `Present` HRESULT.
    PresentFailed(i32),
    /// A bounded render or drain wait expired; accepted work may still be running.
    Timeout,
    /// DXGI returned a back-buffer index the two-buffer swap chain cannot have.
    InvalidBackBuffer(u32),
    /// The run completed its presents but never showed both back buffers.
    BackBufferUnseen([bool; 2]),
    /// The debug layer recorded at least one ERROR or CORRUPTION message.
    Validation(String),
    /// `GetDeviceRemovedReason` reported a removed device.
    DeviceRemoved(i32),
    /// A D3D12/DXGI call returned its typed error.
    Gpu(GpuError),
    /// A Win32 call returned its error.
    Win32(windows::core::Error),
}

impl fmt::Display for FirstFrameCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FirstFrameCause::EarlyClose => f.write_str("the window was closed early"),
            FirstFrameCause::Minimized => f.write_str("the window was minimized"),
            FirstFrameCause::Occluded => f.write_str("the present was occluded"),
            FirstFrameCause::PresentIncomplete(hr) => {
                write!(f, "Present returned an incomplete status ({hr:#010X})")
            }
            FirstFrameCause::PresentFailed(hr) => {
                write!(f, "Present failed ({hr:#010X})")
            }
            FirstFrameCause::Timeout => f.write_str("a submission ticket timed out"),
            FirstFrameCause::InvalidBackBuffer(index) => {
                write!(f, "DXGI reported back buffer {index}, not one of two")
            }
            FirstFrameCause::BackBufferUnseen(seen) => {
                write!(f, "the run never showed both back buffers: {seen:?}")
            }
            FirstFrameCause::Validation(message) => {
                write!(f, "the debug layer reported an error: {message}")
            }
            FirstFrameCause::DeviceRemoved(hr) => {
                write!(f, "the device was removed ({hr:#010X})")
            }
            FirstFrameCause::Gpu(error) => write!(f, "{error}"),
            FirstFrameCause::Win32(error) => write!(f, "a Win32 call failed: {error}"),
        }
    }
}

/// A failed first-frame run: how many frames it accepted, where it stopped, and why.
#[derive(Debug, Clone)]
pub struct FirstFrameFailure {
    pub accepted: u32,
    pub operation: FirstFrameOperation,
    pub cause: FirstFrameCause,
}

impl FirstFrameFailure {
    fn new(accepted: u32, operation: FirstFrameOperation, cause: FirstFrameCause) -> Self {
        Self {
            accepted,
            operation,
            cause,
        }
    }

    /// The native HRESULT of the failed operation, when it reported one.
    pub fn hresult(&self) -> Option<i32> {
        match &self.cause {
            FirstFrameCause::Occluded => Some(DXGI_STATUS_OCCLUDED.0),
            FirstFrameCause::PresentIncomplete(hr)
            | FirstFrameCause::PresentFailed(hr)
            | FirstFrameCause::DeviceRemoved(hr) => Some(*hr),
            FirstFrameCause::Gpu(error) => Some(error.hresult()),
            FirstFrameCause::Win32(error) => Some(error.code().0),
            FirstFrameCause::EarlyClose
            | FirstFrameCause::Minimized
            | FirstFrameCause::Timeout
            | FirstFrameCause::InvalidBackBuffer(_)
            | FirstFrameCause::BackBufferUnseen(_)
            | FirstFrameCause::Validation(_) => None,
        }
    }
}

impl fmt::Display for FirstFrameFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} after {} accepted frame(s), during {:?}",
            self.cause, self.accepted, self.operation
        )?;
        if let Some(hresult) = self.hresult() {
            write!(f, " (HRESULT {hresult:#010X})")?;
        }
        Ok(())
    }
}

/// A completed first-frame run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstFrameReport {
    /// The adapter the device was created on.
    pub adapter: String,
    /// `S_OK` presents, which equals [`FRAMES`] on success.
    pub accepted: u32,
    /// Whether back buffer 0 and back buffer 1 were each presented at least once.
    pub indices_seen: [bool; 2],
}

/// The native operations the windowed loop needs, so the feature-on tests drive the real
/// sequencing with scripted results instead of a second loop.
trait WindowTarget {
    fn adapter_name(&self) -> &str;
    fn back_buffer_index(&mut self) -> u32;
    fn render(&mut self, index: u32, color: [f32; 4]) -> Result<(), FirstFrameCause>;
    fn present(&mut self) -> HRESULT;
    fn end_frame(&mut self);
    /// Service the window's messages; returns whether a close has been requested.
    fn pump(&mut self) -> bool;
    /// Whether Win32 reports the window minimized.
    fn minimized(&mut self) -> bool;
    fn drain(&mut self) -> Result<(), FirstFrameCause>;
    fn validate(&mut self) -> Result<(), FirstFrameCause>;
    /// The device's removal reason after the final drain; `S_OK` means the device is healthy.
    fn removed_reason(&mut self) -> HRESULT;
    /// Log the device's removal reason and DRED breadcrumbs while every GPU owner is alive.
    /// `reason` is the exact HRESULT [`WindowTarget::removed_reason`] returned, and
    /// `first_failure` is the run's first error, including a Present, render or drain failure
    /// that keeps precedence over the final removal.
    fn log_removal(&mut self, reason: HRESULT, first_failure: &FirstFrameFailure);
    /// Release the window and its GPU owners, in that order, after a confirmed drain.
    fn release(self);
    /// Keep every owner alive through process exit because the drain was not confirmed.
    fn retain(self);
}

struct LoopOutcome {
    accepted: u32,
    seen: [bool; 2],
    failure: Option<FirstFrameFailure>,
}

fn band_color(accepted: u32) -> [f32; 4] {
    if (accepted / BAND) % 2 == 0 {
        RED
    } else {
        BLUE
    }
}

/// Runs the frame loop against `target`. The caller drains afterwards, including on an error.
fn run_loop(target: &mut impl WindowTarget) -> LoopOutcome {
    let mut accepted = 0;
    let mut seen = [false; 2];
    while accepted < FRAMES {
        if target.pump() {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::PumpMessages,
                    FirstFrameCause::EarlyClose,
                )),
            };
        }
        if target.minimized() {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::WindowState,
                    FirstFrameCause::Minimized,
                )),
            };
        }
        let index = target.back_buffer_index();
        if index as usize >= seen.len() {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::QueryBackBuffer,
                    FirstFrameCause::InvalidBackBuffer(index),
                )),
            };
        }
        if let Err(cause) = target.render(index, band_color(accepted)) {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::Render,
                    cause,
                )),
            };
        }
        let status = target.present();
        if status == S_OK {
            accepted += 1;
            seen[index as usize] = true;
            target.end_frame();
        } else if status == DXGI_STATUS_OCCLUDED {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::Present,
                    FirstFrameCause::Occluded,
                )),
            };
        } else if status.is_ok() {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::Present,
                    FirstFrameCause::PresentIncomplete(status.0),
                )),
            };
        } else {
            return LoopOutcome {
                accepted,
                seen,
                failure: Some(FirstFrameFailure::new(
                    accepted,
                    FirstFrameOperation::Present,
                    FirstFrameCause::PresentFailed(status.0),
                )),
            };
        }
    }
    LoopOutcome {
        accepted,
        seen,
        failure: None,
    }
}

/// Runs the loop, drains the direct queue, validates the device, checks the final removal reason,
/// and releases or retains the target. A loop error keeps precedence over a later drain,
/// validation, or final-removal error.
fn drive(target: impl WindowTarget) -> Result<FirstFrameReport, FirstFrameFailure> {
    let mut target = target;
    let LoopOutcome {
        accepted,
        seen,
        failure: loop_failure,
    } = run_loop(&mut target);
    let drain = target.drain();
    let drain_failed = drain.is_err();
    let validation = target.validate();
    let mut failure = loop_failure;
    if failure.is_none() {
        failure = drain
            .err()
            .map(|cause| FirstFrameFailure::new(accepted, FirstFrameOperation::Drain, cause));
    }
    if failure.is_none() {
        failure = validation
            .err()
            .map(|cause| FirstFrameFailure::new(accepted, FirstFrameOperation::Validate, cause));
    }
    if failure.is_none() && seen != [true; 2] {
        failure = Some(FirstFrameFailure::new(
            accepted,
            FirstFrameOperation::QueryBackBuffer,
            FirstFrameCause::BackBufferUnseen(seen),
        ));
    }
    let reason = target.removed_reason();
    if reason != S_OK {
        let first_failure = failure.get_or_insert_with(|| {
            FirstFrameFailure::new(
                accepted,
                FirstFrameOperation::Validate,
                FirstFrameCause::DeviceRemoved(reason.0),
            )
        });
        target.log_removal(reason, first_failure);
    }
    let report = FirstFrameReport {
        adapter: target.adapter_name().to_owned(),
        accepted,
        indices_seen: seen,
    };
    if drain_failed {
        target.retain();
    } else {
        target.release();
    }
    match failure {
        Some(failure) => Err(failure),
        None => Ok(report),
    }
}

/// Runs the interactive first-frame smoke on `adapter`.
///
/// DRED auto breadcrumbs are requested before the device is created. Success requires 120
/// `S_OK` presents, both back buffers, a confirmed final direct-queue drain, no debug-layer
/// ERROR/CORRUPTION messages, and a healthy device. Any incomplete result is returned with the
/// accepted count and the first error; a failed drain retains the GPU and window owners through
/// process exit.
pub fn run_first_frame(adapter: TestAdapter) -> Result<FirstFrameReport, FirstFrameFailure> {
    if let Err(error) = dred::enable() {
        tracing::warn!(%error, "DRED auto breadcrumbs unavailable");
    }
    let device = create_device(adapter).map_err(|cause| {
        FirstFrameFailure::new(
            0,
            FirstFrameOperation::CreateDevice,
            FirstFrameCause::Gpu(cause),
        )
    })?;
    device.clear_validation_messages().map_err(|cause| {
        FirstFrameFailure::new(
            0,
            FirstFrameOperation::Validate,
            FirstFrameCause::Gpu(cause),
        )
    })?;
    let spine = Spine::new(&device, SpineConfig::default()).map_err(|cause| {
        FirstFrameFailure::new(
            0,
            FirstFrameOperation::CreateSpine,
            FirstFrameCause::Gpu(cause),
        )
    })?;
    tracing::info!(
        adapter = device.adapter().name.as_str(),
        width = WIDTH,
        height = HEIGHT,
        frames = FRAMES,
        "starting the windowed first-frame smoke"
    );
    let target = WindowedTarget::create(device, spine)?;
    drive(target)
}

struct SetupFailure {
    operation: FirstFrameOperation,
    cause: FirstFrameCause,
}

impl SetupFailure {
    fn new(operation: FirstFrameOperation, cause: FirstFrameCause) -> Self {
        Self { operation, cause }
    }

    fn at(self, accepted: u32) -> FirstFrameFailure {
        FirstFrameFailure::new(accepted, self.operation, self.cause)
    }
}

/// The real window, swap chain, per-buffer targets, spine and device. Field order is the
/// release order: the back buffers and their RTV heaps, then the swap chain, then the spine's
/// queues, then the device, and the HWND last.
struct WindowedTarget {
    buffers: [ClearTarget; BUFFERS as usize],
    swap_chain: IDXGISwapChain3,
    spine: Spine,
    device: GpuDevice,
    window: Window,
}

impl WindowedTarget {
    fn create(device: GpuDevice, spine: Spine) -> Result<Self, FirstFrameFailure> {
        let window = Window::create()
            .map_err(|cause| SetupFailure::new(FirstFrameOperation::CreateWindow, cause).at(0))?;
        let swap_chain =
            create_swap_chain(spine.presentation_queue(), window.hwnd).map_err(|cause| {
                SetupFailure::new(FirstFrameOperation::CreateSwapChain, cause).at(0)
            })?;
        let buffers = create_buffers(&device, &swap_chain).map_err(|cause| {
            SetupFailure::new(FirstFrameOperation::CreateRenderTarget, cause).at(0)
        })?;
        Ok(Self {
            buffers,
            swap_chain,
            spine,
            device,
            window,
        })
    }
}

impl WindowTarget for WindowedTarget {
    fn adapter_name(&self) -> &str {
        self.device.adapter().name.as_str()
    }

    fn back_buffer_index(&mut self) -> u32 {
        // SAFETY: the swap chain is live and the call only reads its current index.
        unsafe { self.swap_chain.GetCurrentBackBufferIndex() }
    }

    fn render(&mut self, index: u32, color: [f32; 4]) -> Result<(), FirstFrameCause> {
        let target = &self.buffers[index as usize];
        let ticket = submit_clear(
            &self.spine,
            target,
            color,
            D3D12_RESOURCE_STATE_PRESENT,
            None,
        )
        .map_err(gpu_cause)?;
        ticket.wait(WAIT).map_err(gpu_cause)
    }

    fn present(&mut self) -> HRESULT {
        // SAFETY: the swap chain is live on its owner thread, and the frame's recorded work has
        // completed before its `Present` is called.
        unsafe { self.swap_chain.Present(1, DXGI_PRESENT(0)) }
    }

    fn end_frame(&mut self) {
        let _ = self.spine.end_frame();
    }

    fn pump(&mut self) -> bool {
        let mut message = MSG::default();
        loop {
            // SAFETY: `message` is a live out slot, and the window belongs to this thread.
            let has_message = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) };
            if !has_message.as_bool() {
                break;
            }
            if message.message == WM_QUIT {
                STOP_REQUESTED.store(true, Ordering::SeqCst);
                break;
            }
            // SAFETY: `message` was filled by PeekMessageW, and dispatch happens on the thread
            // that owns the window.
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        STOP_REQUESTED.load(Ordering::SeqCst)
    }

    fn minimized(&mut self) -> bool {
        // SAFETY: `self.window.hwnd` was created by `CreateWindowExW` on this thread and outlives
        // every call; `IsIconic` only reads the window's minimized state.
        unsafe { IsIconic(self.window.hwnd) }.as_bool()
    }

    fn drain(&mut self) -> Result<(), FirstFrameCause> {
        let ticket = self
            .spine
            .submit(QueueKind::Direct, Vec::new())
            .map_err(gpu_cause)?;
        ticket.wait(WAIT).map_err(gpu_cause)
    }

    fn validate(&mut self) -> Result<(), FirstFrameCause> {
        let reason = self.device.removed_reason();
        if reason != S_OK {
            return Err(FirstFrameCause::DeviceRemoved(reason.0));
        }
        match self.device.validation_errors() {
            Ok(errors) if errors.is_empty() => Ok(()),
            Ok(errors) => {
                for error in &errors {
                    tracing::error!(message = error.as_str(), "debug-layer error");
                }
                Err(FirstFrameCause::Validation(
                    errors.into_iter().next().unwrap_or_default(),
                ))
            }
            Err(cause) => Err(FirstFrameCause::Gpu(cause)),
        }
    }

    fn removed_reason(&mut self) -> HRESULT {
        self.device.removed_reason()
    }

    fn log_removal(&mut self, reason: HRESULT, first_failure: &FirstFrameFailure) {
        let collected = dred::collect(&self.device.device);
        dred::log_removal(reason, Some(first_failure), collected);
    }

    fn release(self) {
        // A confirmed drain allows the owners to go in release order: the buffers and their RTV
        // heaps, the swap chain, the spine's queues, the device, and only then the HWND.
        let Self {
            buffers,
            swap_chain,
            spine,
            device,
            window,
        } = self;
        drop(buffers);
        drop(swap_chain);
        drop(spine);
        drop(device);
        drop(window);
    }

    fn retain(self) {
        tracing::error!(
            "the final drain was not confirmed; retaining the GPU and window owners through exit"
        );
        std::mem::forget(self);
    }
}

fn gpu_cause(error: GpuError) -> FirstFrameCause {
    match error {
        GpuError::SubmissionTimedOut { .. } => FirstFrameCause::Timeout,
        error => FirstFrameCause::Gpu(error),
    }
}

/// A fixed-size top-level window whose close button only records a stop request.
struct Window {
    hwnd: HWND,
}

impl Window {
    fn create() -> Result<Self, FirstFrameCause> {
        STOP_REQUESTED.store(false, Ordering::SeqCst);
        // SAFETY: a null module name requests the running process's module handle.
        let module = unsafe { GetModuleHandleW(None) }.map_err(FirstFrameCause::Win32)?;
        let instance = HINSTANCE(module.0);
        let class_name = w!("emax-first-frame-window");
        // SAFETY: the null instance asks user32 for the system arrow cursor.
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.map_err(FirstFrameCause::Win32)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: `class` is fully initialised and outlives the call; a zero result is the
        // documented registration failure and the thread's last error explains it.
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 {
            return Err(FirstFrameCause::Win32(windows::core::Error::from_thread()));
        }
        // SAFETY: the class is registered, the class name and title are static literals, and no
        // parent, menu or creation parameter is passed.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("emax first frame"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                WIDTH as i32,
                HEIGHT as i32,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(FirstFrameCause::Win32)?;
        // SAFETY: `hwnd` was just created and is owned by this process.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        Ok(Self { hwnd })
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: `self.hwnd` was created by `CreateWindowExW` on this thread, is destroyed
        // exactly once here, and every GPU object that presented to it is already gone.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The only state that survives outside the smoke's owners: the window procedure sets the stop
/// request, and the owner thread reads it between frames. It never outlives the process.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_CLOSE {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
        return LRESULT(0);
    }
    // SAFETY: the default procedure accepts any message this window receives.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn create_swap_chain(
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
) -> Result<IDXGISwapChain3, FirstFrameCause> {
    // SAFETY: plain factory creation with a flags value; no pointers are passed. The debug flag
    // is available because `create_device` enabled the DXGI debug layer before the device existed.
    let factory: IDXGIFactory2 =
        unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_DEBUG) }.map_err(FirstFrameCause::Win32)?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: WIDTH,
        Height: HEIGHT,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFERS,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    // SAFETY: the factory, queue, HWND and description are live for the call; a null fullscreen
    // description and output request the windowed default. The queue is the spine's direct
    // queue, so `Present` and the smoke's submissions share one GPU timeline.
    let swap_chain: IDXGISwapChain1 =
        unsafe { factory.CreateSwapChainForHwnd(queue, hwnd, &desc, None, None) }
            .map_err(FirstFrameCause::Win32)?;
    // SAFETY: `factory` is live and owns the window association; Alt+Enter is left to the app.
    unsafe { factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }
        .map_err(FirstFrameCause::Win32)?;
    swap_chain.cast().map_err(FirstFrameCause::Win32)
}

fn create_buffers(
    device: &GpuDevice,
    swap_chain: &IDXGISwapChain3,
) -> Result<[ClearTarget; BUFFERS as usize], FirstFrameCause> {
    let first = swap_chain_buffer(swap_chain, 0)?;
    let second = swap_chain_buffer(swap_chain, 1)?;
    let first = ClearTarget::new(device, first).map_err(FirstFrameCause::Gpu)?;
    let second = ClearTarget::new(device, second).map_err(FirstFrameCause::Gpu)?;
    Ok([first, second])
}

fn swap_chain_buffer(
    swap_chain: &IDXGISwapChain3,
    index: u32,
) -> Result<ID3D12Resource, FirstFrameCause> {
    // SAFETY: the swap chain is live and `index` names one of its two back buffers.
    unsafe { swap_chain.GetBuffer(index) }.map_err(FirstFrameCause::Win32)
}
