//! Filter/pin shared state.
//!
//! One [`Core`] instance is owned by an [`crate::filter::VirtualCamera`] and
//! shared with its output pin, enumerators and the streaming thread arm. All
//! mutable state lives behind mutexes; COM entry points may be called from the
//! graph-manager thread while the streaming thread is running, so every lock
//! is held only for short, non-blocking operations.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Media::DirectShow::IFilterGraph;
use windows::Win32::Media::DirectShow::{
    IMemAllocator, IMemInputPin, IPin, State_Paused, State_Stopped, FILTER_STATE,
};
use windows::Win32::Media::IReferenceClock;

use crate::com_util::{lock, SendCom};
use crate::media_type::VideoFormat;

/// Filter-global state (`IMediaFilter`/`IBaseFilter`).
pub struct FilterState {
    pub state: FILTER_STATE,
    /// Set through `IBaseFilter::JoinFilterGraph`; held for `FILTER_INFO`.
    pub graph: Option<SendCom<IFilterGraph>>,
    /// Reference clock set through `IMediaFilter::SetSyncSource`.
    pub clock: Option<SendCom<IReferenceClock>>,
    /// Filter instance name (from `JoinFilterGraph`).
    pub name: [u16; 128],
}

/// Pin connection state.
pub struct Connection {
    pub downstream: Option<SendCom<IPin>>,
    pub mem_input: Option<SendCom<IMemInputPin>>,
    pub allocator: Option<SendCom<IMemAllocator>>,
    /// Actual buffer size the allocator accepted.
    pub buffer_size: usize,
    /// Negotiated type (set when the pin is connected).
    pub media_type: Option<VideoFormat>,
    /// Format selected through `IAMStreamConfig::SetFormat` / `GetFormat`.
    pub selected: VideoFormat,
}

impl Connection {
    pub fn new(selected: VideoFormat) -> Self {
        Self {
            downstream: None,
            mem_input: None,
            allocator: None,
            buffer_size: 0,
            media_type: None,
            selected,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.downstream.is_some()
    }
}

/// State shared by the filter object, its pin and the streaming thread.
pub struct Core {
    pub state: Mutex<FilterState>,
    pub conn: Mutex<Connection>,
    pub thread: Mutex<Option<JoinHandle<()>>>,
    /// Set when the streaming thread should exit its loop.
    pub stop: AtomicBool,
    /// Raw `IBaseFilter` pointer, used by `IPin::QueryPinInfo`. Written once
    /// after the filter interface is created; never released by us (the filter
    /// owns this object).
    pub filter_ptr: AtomicPtr<c_void>,
}

impl Core {
    pub fn new(default_format: VideoFormat) -> Self {
        Self {
            state: Mutex::new(FilterState {
                state: State_Stopped,
                graph: None,
                clock: None,
                name: [0; 128],
            }),
            conn: Mutex::new(Connection::new(default_format)),
            thread: Mutex::new(None),
            stop: AtomicBool::new(false),
            filter_ptr: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    pub fn current_state(&self) -> FILTER_STATE {
        lock(&self.state).state
    }

    pub fn set_state(&self, state: FILTER_STATE) -> FILTER_STATE {
        let mut s = lock(&self.state);
        let old = s.state;
        s.state = state;
        old
    }

    /// Commits the downstream allocator and starts the streaming thread.
    ///
    /// Called from `IMediaFilter::Run`; idempotent if the thread is already
    /// alive.
    pub fn start_stream(self: &Arc<Self>) {
        self.stop.store(false, Ordering::SeqCst);
        let allocator = lock(&self.conn).allocator.clone();
        if let Some(allocator) = allocator {
            // SAFETY: allocator is a live COM object we hold a reference to.
            unsafe {
                let _ = allocator.get().Commit();
            }
        }

        let mut slot = lock(&self.thread);
        if slot.is_some() {
            return;
        }
        let core = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("RustCamVcamStream".into())
            .spawn(move || crate::stream::stream_thread(core));
        match spawned {
            Ok(handle) => *slot = Some(handle),
            Err(_) => {
                // No thread: the graph will run but deliver no samples. Better
                // than aborting the host process; Run still returns S_OK.
            }
        }
    }

    /// Stops and joins the streaming thread, then decommits the allocator.
    pub fn stop_stream(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let handle = lock(&self.thread).take();
        let allocator = lock(&self.conn).allocator.clone();
        if let Some(allocator) = allocator {
            // SAFETY: live COM object. Decommit releases samples and makes a
            // worker blocked in GetBuffer return with an error instead of
            // waiting forever, so the join below cannot hang.
            unsafe {
                let _ = allocator.get().Decommit();
            }
        }
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Stops streaming if the thread is alive (used from `Drop`/`Disconnect`).
    pub fn ensure_stopped(&self) {
        if lock(&self.thread).is_some() {
            self.stop_stream();
        }
    }

    pub fn set_paused(&self) {
        self.set_state(State_Paused);
    }

    /// True when the filter is in a state where pins may be renegotiated.
    pub fn can_reconfigure(&self) -> bool {
        self.current_state() == State_Stopped
    }
}
