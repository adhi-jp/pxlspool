// pxlspool patch: identify the current pool after a window startup restart.
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool, AtomicI32, AtomicPtr, AtomicU8};
// pxlspool patch: pace repeated startup replacements for a window that keeps changing size.
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
// pxlspool patch: check the owning HWND before accepting a window's first frame.
use windows::Win32::Foundation::{E_UNEXPECTED, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
// pxlspool patch: defer session restart to the capture thread message loop.
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow, PostThreadMessageW, WM_APP, WM_QUIT};
use windows::core::{HSTRING, IInspectable, Interface};

use crate::capture::{GraphicsCaptureApiError, GraphicsCaptureApiHandler};
use crate::d3d11::{self, SendDirectX, create_direct3d_device};
use crate::frame::Frame;
use crate::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings,
};

// pxlspool patch: A second buffer lets WGC capture the next refresh while the callback still holds the current frame.
const FRAME_POOL_BUFFER_COUNT: i32 = 2;

// pxlspool patch: lets tests of the app fail one frame before the handler sees it. Release builds ignore it.
#[doc(hidden)]
pub static FAIL_NEXT_FRAME: AtomicBool = AtomicBool::new(false);

// pxlspool patch: tell the handler once, even when the item closes during a stop or a failed restart.
fn end_capture<T: GraphicsCaptureApiHandler>(
    callback: &Mutex<T>,
    halt: &AtomicBool,
    result: &Mutex<Option<GraphicsCaptureApiError<T::Error>>>,
    thread_id: u32,
) -> windows::core::Result<()> {
    if halt.swap(true, atomic::Ordering::Relaxed) {
        return Ok(());
    }
    if let Err(error) = callback.lock().on_closed() {
        result.lock().get_or_insert(GraphicsCaptureApiError::FrameHandlerError(error));
    }
    unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM::default(), LPARAM::default()) }
}

// pxlspool patch: Windows drops errors returned from event handlers. Keep the first error and stop here.
fn end_after_error<T: GraphicsCaptureApiHandler>(
    error: Error,
    callback: &Mutex<T>,
    halt: &AtomicBool,
    result: &Mutex<Option<GraphicsCaptureApiError<T::Error>>>,
    thread_id: u32,
) {
    result.lock().get_or_insert(GraphicsCaptureApiError::GraphicsCaptureApiError(error));
    let _ = end_capture(callback, halt, result, thread_id);
}

#[derive(thiserror::Error, Eq, PartialEq, Clone, Debug)]
/// Errors that can occur when configuring or running a Windows Graphics Capture session.
pub enum Error {
    /// The Windows Graphics Capture API is not available on this OS.
    #[error("The Graphics Capture API is not supported on this platform.")]
    Unsupported,
    /// Toggling cursor capture isn't supported on this platform/OS build.
    #[error("Toggling cursor capture is not supported by the Graphics Capture API on this platform.")]
    CursorConfigUnsupported,
    /// Toggling the capture border isn't supported on this platform/OS build.
    #[error("Toggling the capture border is not supported by the Graphics Capture API on this platform.")]
    BorderConfigUnsupported,
    /// Capturing secondary (owned) windows isn't supported on this platform/OS build.
    #[error("Capturing secondary windows is not supported by the Graphics Capture API on this platform.")]
    SecondaryWindowsUnsupported,
    /// Setting a minimum frame update interval isn't supported on this platform/OS build.
    #[error("Setting a minimum update interval is not supported by the Graphics Capture API on this platform.")]
    MinimumUpdateIntervalUnsupported,
    /// Dirty region tracking isn't supported on this platform/OS build.
    #[error("Dirty region tracking is not supported by the Graphics Capture API on this platform.")]
    DirtyRegionUnsupported,
    /// Capture has already been started for this session.
    #[error("The capture has already been started.")]
    AlreadyStarted,
    /// Underlying Direct3D (D3D11) error.
    ///
    /// Wraps [`crate::d3d11::Error`].
    #[error("DirectX error: {0}")]
    DirectXError(#[from] d3d11::Error),
    /// Window helper error.
    ///
    /// Wraps [`crate::window::Error`].
    #[error("Window error: {0}")]
    WindowError(#[from] crate::window::Error),
    /// A Windows Runtime/Win32 API call failed.
    ///
    /// Wraps [`windows::core::Error`].
    #[error("Windows API error: {0}")]
    WindowsError(#[from] windows::core::Error),
}

/// Provides a way to gracefully stop the capture session thread.
pub struct InternalCaptureControl {
    stop: Arc<AtomicBool>,
}

impl InternalCaptureControl {
    /// Constructs a new `InternalCaptureControl` struct.
    #[inline]
    #[must_use]
    pub const fn new(stop: Arc<AtomicBool>) -> Self {
        Self { stop }
    }

    /// Signals the capture thread to stop.
    #[inline]
    pub fn stop(self) {
        self.stop.store(true, atomic::Ordering::Relaxed);
    }
}

// pxlspool patch: restart on the capture thread after FrameArrived has released its frame.
pub(crate) const RESTART_WINDOW_CAPTURE_MESSAGE: u32 = WM_APP + 0x442;
// pxlspool patch: limit startup replacements while waiting for a usable frame.
const MAX_WINDOW_RESTART_ATTEMPTS: u8 = 2;

// pxlspool patch: only window captures can restart their session while waiting for the first frame.
struct WindowStartup {
    active_pool: AtomicPtr<c_void>,
    restart_queued: AtomicBool,
    restart_attempts: AtomicU8,
    fixed_pool: bool,
    minimum_size: i32,
}

// pxlspool patch: a changed window may need a fresh frame even if its content has stopped updating.
enum StartupFrameAction {
    Accept,
    Skip,
    Restart,
}

impl WindowStartup {
    // pxlspool patch: a new minimization before the first frame starts a new restore attempt.
    fn observe_minimized(&self, hwnd: HWND) -> bool {
        let minimized = unsafe { IsIconic(hwnd) }.as_bool();
        if minimized {
            self.restart_attempts.store(0, atomic::Ordering::Relaxed);
        }
        minimized
    }

    // pxlspool patch: decide before discarding a frame. Honor a queued restart even if the size reverts.
    fn first_frame_action(
        &self,
        item: &GraphicsCaptureItem,
        hwnd: HWND,
        content: SizeInt32,
        pool: SizeInt32,
    ) -> windows::core::Result<StartupFrameAction> {
        if self.observe_minimized(hwnd) {
            return Ok(StartupFrameAction::Skip);
        }
        let can_restart = self.restart_attempts.load(atomic::Ordering::Relaxed) < MAX_WINDOW_RESTART_ATTEMPTS;
        if self.fixed_pool && !can_restart {
            return Ok(StartupFrameAction::Accept);
        }

        let current = item.Size()?;
        if current.Width < self.minimum_size || current.Height < self.minimum_size {
            return Ok(StartupFrameAction::Skip);
        }
        let resizes_pool = if self.fixed_pool {
            current.Width > pool.Width || current.Height > pool.Height
        } else {
            current != pool
        };
        if current == content && !resizes_pool {
            return Ok(StartupFrameAction::Accept);
        }
        if !self.fixed_pool && resizes_pool {
            // Lossless requires a pool that matches the window's new dimensions.
            self.restart_attempts.store(0, atomic::Ordering::Relaxed);
        } else if !can_restart {
            return Err(windows::core::Error::new(
                E_UNEXPECTED,
                "Window capture did not deliver a frame at the current window size",
            ));
        }
        Ok(StartupFrameAction::Restart)
    }
}

// pxlspool patch: apply exactly the same options when constructing either capture session.
#[derive(Clone, Copy)]
struct SessionSettings {
    cursor_capture_settings: CursorCaptureSettings,
    draw_border_settings: DrawBorderSettings,
    secondary_window_settings: SecondaryWindowSettings,
    minimum_update_interval_settings: MinimumUpdateIntervalSettings,
    dirty_region_settings: DirtyRegionSettings,
}

impl SessionSettings {
    fn apply(self, session: &GraphicsCaptureSession) -> Result<(), Error> {
        let Self {
            cursor_capture_settings,
            draw_border_settings,
            secondary_window_settings,
            minimum_update_interval_settings,
            dirty_region_settings,
        } = self;
        if cursor_capture_settings != CursorCaptureSettings::Default {
            if GraphicsCaptureApi::is_cursor_settings_supported()? {
                match cursor_capture_settings {
                    CursorCaptureSettings::Default => (),
                    CursorCaptureSettings::WithCursor => session.SetIsCursorCaptureEnabled(true)?,
                    CursorCaptureSettings::WithoutCursor => session.SetIsCursorCaptureEnabled(false)?,
                };
            } else {
                return Err(Error::CursorConfigUnsupported);
            }
        }

        if draw_border_settings != DrawBorderSettings::Default {
            if GraphicsCaptureApi::is_border_settings_supported()? {
                match draw_border_settings {
                    DrawBorderSettings::Default => (),
                    DrawBorderSettings::WithBorder => {
                        session.SetIsBorderRequired(true)?;
                    }
                    DrawBorderSettings::WithoutBorder => session.SetIsBorderRequired(false)?,
                }
            } else {
                return Err(Error::BorderConfigUnsupported);
            }
        }

        if secondary_window_settings != SecondaryWindowSettings::Default {
            if GraphicsCaptureApi::is_secondary_windows_supported()? {
                match secondary_window_settings {
                    SecondaryWindowSettings::Default => (),
                    SecondaryWindowSettings::Include => session.SetIncludeSecondaryWindows(true)?,
                    SecondaryWindowSettings::Exclude => session.SetIncludeSecondaryWindows(false)?,
                }
            } else {
                return Err(Error::SecondaryWindowsUnsupported);
            }
        }

        if minimum_update_interval_settings != MinimumUpdateIntervalSettings::Default {
            if GraphicsCaptureApi::is_minimum_update_interval_supported()? {
                match minimum_update_interval_settings {
                    MinimumUpdateIntervalSettings::Default => (),
                    MinimumUpdateIntervalSettings::Custom(duration) => {
                        session.SetMinUpdateInterval(duration.into())?;
                    }
                }
            } else {
                return Err(Error::MinimumUpdateIntervalUnsupported);
            }
        }

        if dirty_region_settings != DirtyRegionSettings::Default {
            if GraphicsCaptureApi::is_dirty_region_supported()? {
                match dirty_region_settings {
                    DirtyRegionSettings::Default => (),
                    DirtyRegionSettings::ReportOnly => {
                        session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly)?
                    }
                    DirtyRegionSettings::ReportAndRender => {
                        session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportAndRender)?
                    }
                }
            } else {
                return Err(Error::DirtyRegionUnsupported);
            }
        }

        Ok(())
    }
}

/// Manages a graphics capture session using the Windows Graphics Capture API.
pub struct GraphicsCaptureApi {
    /// The [`windows::Graphics::Capture::GraphicsCaptureItem`] to be captured (e.g., a window or
    /// monitor).
    item_with_details: GraphicsCaptureItemType,
    /// The Direct3D 11 device used for the capture.
    _d3d_device: ID3D11Device,
    /// The WinRT [`windows::Graphics::DirectX::Direct3D11::IDirect3DDevice`] wrapper.
    // pxlspool patch: reuse the same Direct3D device and settings for the retry.
    direct3d_device: IDirect3DDevice,
    pixel_format: DirectXPixelFormat,
    session_settings: SessionSettings,
    window_startup: Option<Arc<WindowStartup>>,
    last_window_restart: Option<Instant>,
    pool_size: Arc<(AtomicI32, AtomicI32)>,
    /// The Direct3D 11 device context.
    _d3d_device_context: ID3D11DeviceContext,
    /// The frame pool that provides frames for the capture session.
    frame_pool: Option<Direct3D11CaptureFramePool>,
    /// The graphics capture session itself.
    session: Option<GraphicsCaptureSession>,
    /// An atomic boolean flag to signal the capture thread to stop.
    halt: Arc<AtomicBool>,
    /// A flag indicating whether the capture session is currently active.
    active: bool,
    /// The token for the `Closed` event handler.
    capture_closed_event_token: i64,
    /// The token for the `FrameArrived` event handler.
    frame_arrived_event_token: i64,
    // pxlspool patch: attach the same frame callback to a replacement pool.
    frame_handler: TypedEventHandler<Direct3D11CaptureFramePool, IInspectable>,
}

impl GraphicsCaptureApi {
    /// Constructs a new [`GraphicsCaptureApi`] instance.
    ///
    /// For parameter details, see the type names in the signature; complex behavior is documented
    /// inline below where relevant.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn new<T: GraphicsCaptureApiHandler<Error = E> + Send + 'static, E: Send + Sync + 'static>(
        d3d_device: ID3D11Device,
        d3d_device_context: ID3D11DeviceContext,
        item_with_details: GraphicsCaptureItemType,
        callback: Arc<Mutex<T>>,
        cursor_capture_settings: CursorCaptureSettings,
        draw_border_settings: DrawBorderSettings,
        secondary_window_settings: SecondaryWindowSettings,
        minimum_update_interval_settings: MinimumUpdateIntervalSettings,
        dirty_region_settings: DirtyRegionSettings,
        color_format: ColorFormat,
        thread_id: u32,
        // pxlspool patch: also carries errors from outside the handler.
        result: Arc<Mutex<Option<GraphicsCaptureApiError<E>>>>,
    ) -> Result<Self, Error> {
        // Check support
        if !Self::is_supported()? {
            return Err(Error::Unsupported);
        }

        if cursor_capture_settings != CursorCaptureSettings::Default && !Self::is_cursor_settings_supported()? {
            return Err(Error::CursorConfigUnsupported);
        }

        if draw_border_settings != DrawBorderSettings::Default && !Self::is_border_settings_supported()? {
            return Err(Error::BorderConfigUnsupported);
        }

        if secondary_window_settings != SecondaryWindowSettings::Default && !Self::is_secondary_windows_supported()? {
            return Err(Error::SecondaryWindowsUnsupported);
        }

        if minimum_update_interval_settings != MinimumUpdateIntervalSettings::Default
            && !Self::is_minimum_update_interval_supported()?
        {
            return Err(Error::MinimumUpdateIntervalUnsupported);
        }

        if dirty_region_settings != DirtyRegionSettings::Default && !Self::is_dirty_region_supported()? {
            return Err(Error::DirtyRegionUnsupported);
        }

        // Pre-calculate the title bar height so each frame doesn't need to do it
        let title_bar_height = match item_with_details {
            GraphicsCaptureItemType::Window((_, window)) => Some(window.title_bar_height()?),
            GraphicsCaptureItemType::Monitor(_) => None,
            GraphicsCaptureItemType::Unknown(_) => None,
        };

        let item = match &item_with_details {
            GraphicsCaptureItemType::Window((item, _)) => item,
            GraphicsCaptureItemType::Monitor((item, _)) => item,
            GraphicsCaptureItemType::Unknown((item, _)) => item,
        };

        // Create DirectX devices
        let direct3d_device = create_direct3d_device(&d3d_device)?;

        let pixel_format = DirectXPixelFormat(color_format as i32);

        // pxlspool patch: read the handler's resize policy once, before registering the frame callback.
        let (fixed_window, stop_on_resize) = {
            let handler = callback.lock();
            (
                matches!(item_with_details, GraphicsCaptureItemType::Window(_)) && handler.fixed_window_pool(),
                handler.stop_on_resize(),
            )
        };
        // pxlspool patch: a window can resize between the initial Size query and the first frame.
        let capture_window = match &item_with_details {
            GraphicsCaptureItemType::Window((item, window)) => Some((item.clone(), *window)),
            _ => None,
        };
        let mut initial_size = item.Size()?;
        if fixed_window {
            initial_size.Width = initial_size.Width.max(2);
            initial_size.Height = initial_size.Height.max(2);
        }
        let session_settings = SessionSettings {
            cursor_capture_settings,
            draw_border_settings,
            secondary_window_settings,
            minimum_update_interval_settings,
            dirty_region_settings,
        };
        // pxlspool patch: track the physical pool size, including after replacing the pool.
        let frame_pool =
            Direct3D11CaptureFramePool::Create(&direct3d_device, pixel_format, FRAME_POOL_BUFFER_COUNT, initial_size)?;
        let pool_size = Arc::new((AtomicI32::new(initial_size.Width), AtomicI32::new(initial_size.Height)));
        let window_startup = capture_window.as_ref().map(|_| {
            Arc::new(WindowStartup {
                active_pool: AtomicPtr::new(frame_pool.as_raw()),
                restart_queued: AtomicBool::new(false),
                restart_attempts: AtomicU8::new(0),
                fixed_pool: fixed_window,
                minimum_size: if fixed_window { 2 } else { 1 },
            })
        });

        // Create capture session
        let session = frame_pool.CreateCaptureSession(item)?;

        // Indicates if the capture is closed
        let halt = Arc::new(AtomicBool::new(false));

        // Set capture session closed event
        let capture_closed_event_token =
            item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new({
                // Init
                let callback_closed = callback.clone();
                let halt_closed = halt.clone();
                let result_closed = result.clone();

                // pxlspool patch: share the same close notification with failed frame acquisition and restart.
                move |_, _| end_capture(&callback_closed, &halt_closed, &result_closed, thread_id)
            }))?;

        // pxlspool patch: register the same handler when replacing the window's initial pool.
        let frame_handler = TypedEventHandler::<
            Direct3D11CaptureFramePool,
            IInspectable,
        >::new({
            let halt_frame_pool = halt.clone();
            let d3d_device_frame_pool = d3d_device.clone();
            let context = d3d_device_context.clone();
            let result_frame_pool = result;

            // pxlspool patch: the first frame counts only when the capture handler accepts it.
            let window_start = capture_window.zip(window_startup.clone());
            let awaiting_first_frame = AtomicBool::new(true);
            let pool_size = pool_size.clone();
            let callback_frame_pool = callback;
            let direct3d_device_recreate = SendDirectX::new(direct3d_device.clone());

            move |frame, _| {
                // Return early if the capture is closed
                if halt_frame_pool.load(atomic::Ordering::Relaxed) {
                    return Ok(());
                }

                let Some(frame_pool) = frame.as_ref() else {
                    return Ok(());
                };
                // pxlspool patch: events already queued for the old pool may arrive after it closes.
                if window_start.as_ref().is_some_and(|(_, startup)| {
                    startup.active_pool.load(atomic::Ordering::Acquire) != frame_pool.as_raw()
                }) {
                    return Ok(());
                }
                // pxlspool patch: any error before the handler runs ends the capture.
                let next_frame = || -> windows::core::Result<_> {
                    let frame = match frame_pool.TryGetNextFrame() {
                        // An event can outlive its frame, for example when a resize discarded the queue.
                        // The bindings report that null frame as an error with a success code.
                        Err(error) if error.code().is_ok() => return Ok(None),
                        frame => frame?,
                    };
                    let first_frame = awaiting_first_frame.load(atomic::Ordering::Relaxed);
                    let first_window = window_start.as_ref().filter(|_| first_frame);
                    // pxlspool patch: release pending frames instead of filling the pool while the restart is queued.
                    if first_window.is_some_and(|(_, startup)| {
                        startup.restart_queued.load(atomic::Ordering::Relaxed)
                    }) {
                        return Ok(None);
                    }
                    if cfg!(debug_assertions) && FAIL_NEXT_FRAME.swap(false, atomic::Ordering::Relaxed) {
                        return Err(windows::Win32::Foundation::E_FAIL.into());
                    }

                    // Get frame content size
                    let frame_content_size = frame.ContentSize()?;

                    let current_pool = SizeInt32 {
                        Width: pool_size.0.load(atomic::Ordering::Relaxed),
                        Height: pool_size.1.load(atomic::Ordering::Relaxed),
                    };
                    // pxlspool patch: replacing the session requests a fresh first frame, even for a static window.
                    if let Some(((item, window), startup)) = first_window {
                        match startup.first_frame_action(item, HWND(window.as_raw_hwnd()), frame_content_size, current_pool)? {
                            StartupFrameAction::Accept => {}
                            StartupFrameAction::Skip => return Ok(None),
                            StartupFrameAction::Restart => {
                                drop(frame);
                                if !startup.restart_queued.swap(true, atomic::Ordering::Relaxed) {
                                    unsafe {
                                        PostThreadMessageW(
                                            thread_id,
                                            RESTART_WINDOW_CAPTURE_MESSAGE,
                                            WPARAM::default(),
                                            LPARAM::default(),
                                        )?;
                                    }
                                }
                                return Ok(None);
                            }
                        }
                    }
                    // pxlspool patch: recreating the pool can discard the only frame that reports a size change.
                    if stop_on_resize && !first_frame && frame_content_size != current_pool {
                        drop(frame);
                        if frame_content_size.Width > 0
                            && frame_content_size.Height > 0
                            && !window_start.as_ref().is_some_and(|((_, window), _)| {
                                unsafe { IsIconic(HWND(window.as_raw_hwnd())) }.as_bool()
                            })
                        {
                            end_capture(&callback_frame_pool, &halt_frame_pool, &result_frame_pool, thread_id)?;
                        }
                        return Ok(None);
                    }
                    // pxlspool patch: fixed pools retain their dimensions once the restart budget is used.
                    let next_size = if fixed_window {
                        let minimum = if first_frame { 2 } else { 1 };
                        if frame_content_size.Width < minimum || frame_content_size.Height < minimum {
                            return Ok(None);
                        }
                        current_pool
                    } else {
                        frame_content_size
                    };
                    if next_size != current_pool {
                        drop(frame);

                        let direct3d_device_recreate = &direct3d_device_recreate;
                        // pxlspool patch: Keep both buffers when resizing the pool, and retry once.
                        let recreate = || {
                            frame_pool.Recreate(
                                &direct3d_device_recreate.0,
                                pixel_format,
                                FRAME_POOL_BUFFER_COUNT,
                                next_size,
                            )
                        };
                        recreate().or_else(|_| recreate())?;

                        // pxlspool patch: track the physical pool dimensions, not the window size.
                        pool_size.0.store(next_size.Width, atomic::Ordering::Relaxed);
                        pool_size.1.store(next_size.Height, atomic::Ordering::Relaxed);

                        return Ok(None);
                    }

                    // Get frame surface
                    let frame_surface = frame.Surface()?;

                    // Convert surface to texture
                    let frame_dxgi_interface = frame_surface.cast::<IDirect3DDxgiInterfaceAccess>()?;
                    let frame_texture = unsafe { frame_dxgi_interface.GetInterface::<ID3D11Texture2D>()? };

                    // Get texture settings
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { frame_texture.GetDesc(&mut desc) }

                    // pxlspool patch: A queued frame can report the new content size on an old pool surface.
                    if desc.Width != current_pool.Width as u32 || desc.Height != current_pool.Height as u32 {
                        drop(frame);
                        return Ok(None);
                    }

                    // pxlspool patch: pixels beyond ContentSize are undefined, and larger windows are clipped.
                    let valid_size = (
                        desc.Width.min(frame_content_size.Width as u32),
                        desc.Height.min(frame_content_size.Height as u32),
                    );
                    Ok(Some((frame, frame_surface, frame_texture, desc, valid_size, first_frame)))
                };
                let (frame, frame_surface, frame_texture, desc, valid_size, first_frame) = match next_frame() {
                    Ok(Some(next)) => next,
                    Ok(None) => return Ok(()),
                    Err(error) => {
                        end_after_error(
                            error.into(), &callback_frame_pool, &halt_frame_pool, &result_frame_pool, thread_id,
                        );
                        return Ok(());
                    }
                };

                // Create a frame
                let mut frame = Frame::new(
                    frame,
                    &d3d_device_frame_pool,
                    frame_surface,
                    frame_texture,
                    &context,
                    desc,
                    color_format,
                    title_bar_height,
                );
                // pxlspool patch: reuse the content size from this frame's pool check.
                frame.valid_size = valid_size;

                // Init internal capture control
                let stop = Arc::new(AtomicBool::new(false));
                let internal_capture_control = InternalCaptureControl::new(stop.clone());

                // Send the frame to the callback struct
                let result = callback_frame_pool.lock().on_frame_arrived(&mut frame, internal_capture_control);
                let stopped = stop.load(atomic::Ordering::Relaxed);
                // pxlspool patch: leave the startup state only after delivering a frame successfully.
                if first_frame && result.is_ok() && !stopped {
                    let _ = awaiting_first_frame.compare_exchange(
                        true, false, atomic::Ordering::Relaxed, atomic::Ordering::Relaxed,
                    );
                }

                // If the user signals to stop or an error occurs, halt the capture.
                if stopped || result.is_err() {
                    if let Err(e) = result {
                        // pxlspool patch: keep the first error.
                        result_frame_pool.lock().get_or_insert(GraphicsCaptureApiError::FrameHandlerError(e));
                    }

                    // pxlspool patch: a concurrent close or stop may have already begun shutting down this loop.
                    if !halt_frame_pool.swap(true, atomic::Ordering::Relaxed) {
                        unsafe {
                            PostThreadMessageW(thread_id, WM_QUIT, WPARAM::default(), LPARAM::default())?;
                        }
                    }
                }

                Result::Ok(())
            }
        });
        let frame_arrived_event_token = frame_pool.FrameArrived(&frame_handler)?;

        // pxlspool patch: share the session settings with the startup retry.
        session_settings.apply(&session)?;

        Ok(Self {
            item_with_details,
            _d3d_device: d3d_device,
            direct3d_device,
            pixel_format,
            session_settings,
            window_startup,
            last_window_restart: None,
            pool_size,
            _d3d_device_context: d3d_device_context,
            frame_pool: Some(frame_pool),
            session: Some(session),
            halt,
            active: false,
            frame_arrived_event_token,
            frame_handler,
            capture_closed_event_token,
        })
    }

    // pxlspool patch: run on the owning message loop after FrameArrived has returned.
    pub(crate) fn restart_window_capture<T: GraphicsCaptureApiHandler>(
        &mut self,
        callback: &Mutex<T>,
        result: &Mutex<Option<GraphicsCaptureApiError<T::Error>>>,
        thread_id: u32,
    ) {
        let Err(error) = self.replace_window_session() else { return };
        // pxlspool patch: the window can close during replacement before WGC delivers Closed.
        if self.halt.load(atomic::Ordering::Relaxed) {
            return;
        }
        if let GraphicsCaptureItemType::Window((_, window)) = &self.item_with_details
            && !unsafe { IsWindow(Some(HWND(window.as_raw_hwnd()))) }.as_bool()
        {
            let _ = end_capture(callback, &self.halt, result, thread_id);
            return;
        }
        end_after_error(error, callback, &self.halt, result, thread_id);
    }

    // pxlspool patch: closing the old session can make its pool unusable. Replace both while keeping the item,
    // capture handler and Closed subscription.
    fn replace_window_session(&mut self) -> Result<(), Error> {
        let Some(startup) = &self.window_startup else { return Ok(()) };
        if self.halt.load(atomic::Ordering::Relaxed) || !startup.restart_queued.load(atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let GraphicsCaptureItemType::Window((item, window)) = &self.item_with_details else { return Ok(()) };
        let hwnd = HWND(window.as_raw_hwnd());
        // pxlspool patch: limit startup churn on a continuously resizing lossless window. Stop can interrupt the wait.
        if !startup.fixed_pool && let Some(previous) = self.last_window_restart {
            let deadline = previous + Duration::from_millis(100);
            while !self.halt.load(atomic::Ordering::Relaxed) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            if self.halt.load(atomic::Ordering::Relaxed) {
                return Ok(());
            }
        }
        // The frame callback discarded a frame to request this replacement. Complete it even if the size reverted.
        if startup.observe_minimized(hwnd) {
            startup.restart_queued.store(false, atomic::Ordering::Relaxed);
            return Ok(());
        }
        let size = item.Size()?;
        if startup.observe_minimized(hwnd) || size.Width < startup.minimum_size || size.Height < startup.minimum_size {
            startup.restart_queued.store(false, atomic::Ordering::Relaxed);
            return Ok(());
        }
        if self.halt.load(atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let missing_resource = || windows::core::Error::from(E_UNEXPECTED);
        let old_pool = self.frame_pool.as_ref().ok_or_else(missing_resource)?;
        let old_session = self.session.as_ref().ok_or_else(missing_resource)?;

        if !startup.fixed_pool {
            self.last_window_restart = Some(Instant::now());
        }
        startup.restart_attempts.fetch_add(1, atomic::Ordering::Relaxed);
        startup.active_pool.store(std::ptr::null_mut(), atomic::Ordering::Release);
        old_session.Close()?;
        self.session = None;
        old_pool.RemoveFrameArrived(self.frame_arrived_event_token)?;
        old_pool.Close()?;
        self.frame_pool = None;
        if self.halt.load(atomic::Ordering::Relaxed) {
            return Ok(());
        }

        let pool = Direct3D11CaptureFramePool::Create(
            &self.direct3d_device, self.pixel_format, FRAME_POOL_BUFFER_COUNT, size,
        )?;
        self.frame_arrived_event_token = match pool.FrameArrived(&self.frame_handler) {
            Ok(token) => token,
            Err(error) => {
                let _ = pool.Close();
                return Err(error.into());
            }
        };
        self.frame_pool = Some(pool);
        let pool = self.frame_pool.as_ref().ok_or_else(missing_resource)?;
        self.session = Some(pool.CreateCaptureSession(item)?);
        let session = self.session.as_ref().ok_or_else(missing_resource)?;
        self.session_settings.apply(session)?;
        if self.halt.load(atomic::Ordering::Relaxed) {
            return Ok(());
        }
        self.pool_size.0.store(size.Width, atomic::Ordering::Relaxed);
        self.pool_size.1.store(size.Height, atomic::Ordering::Relaxed);
        // pxlspool patch: start even if the window was minimized during replacement, so it can capture the next restore.
        startup.observe_minimized(hwnd);
        startup.restart_queued.store(false, atomic::Ordering::Relaxed);
        startup.active_pool.store(pool.as_raw(), atomic::Ordering::Release);
        session.StartCapture()?;
        Ok(())
    }

    /// Starts the capture.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyStarted`] when called more than once
    /// - [`Error::WindowsError`] for failures starting the capture session
    #[inline]
    pub fn start_capture(&mut self) -> Result<(), Error> {
        if self.active {
            return Err(Error::AlreadyStarted);
        }

        if let Some(session) = &self.session {
            session.StartCapture()?;
        }
        self.active = true;

        Ok(())
    }

    /// Stops the capture session and cleans up resources.
    #[inline]
    pub fn stop_capture(mut self) {
        self.cleanup();
    }

    /// Gets the halt handle.
    ///
    /// # Returns
    ///
    /// Returns an `Arc<AtomicBool>` that can be used to check if the capture is halted.
    #[inline]
    #[must_use]
    pub fn halt_handle(&self) -> Arc<AtomicBool> {
        self.halt.clone()
    }

    /// Checks if the Windows Graphics Capture API is supported.
    #[inline]
    pub fn is_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsApiContractPresentByMajor(&HSTRING::from("Windows.Foundation.UniversalApiContract"), 8)?
            && GraphicsCaptureSession::IsSupported()?)
    }

    /// Checks if the cursor capture settings can be changed.
    #[inline]
    pub fn is_cursor_settings_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsCursorCaptureEnabled"),
        )? && Self::is_supported()?)
    }

    /// Checks if the capture border settings can be changed.
    #[inline]
    pub fn is_border_settings_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsBorderRequired"),
        )? && Self::is_supported()?)
    }

    /// Checks if capturing secondary windows is supported.
    #[inline]
    pub fn is_secondary_windows_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IncludeSecondaryWindows"),
        )? && Self::is_supported()?)
    }

    /// Checks if setting a minimum update interval is supported.
    #[inline]
    pub fn is_minimum_update_interval_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("MinUpdateInterval"),
        )? && Self::is_supported()?)
    }

    /// Checks if dirty region tracking is supported.
    #[inline]
    pub fn is_dirty_region_supported() -> Result<bool, Error> {
        Ok(ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("DirtyRegionMode"),
        )? && Self::is_supported()?)
    }

    fn cleanup(&mut self) {
        // pxlspool patch: ignore any queued callbacks before closing the session and pool.
        self.halt.store(true, atomic::Ordering::Relaxed);
        if let Some(frame_pool) = self.frame_pool.take() {
            let _ = frame_pool.RemoveFrameArrived(self.frame_arrived_event_token);
            let _ = frame_pool.Close();
        }

        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }

        let item = match &self.item_with_details {
            GraphicsCaptureItemType::Window((item, _)) => item,
            GraphicsCaptureItemType::Monitor((item, _)) => item,
            GraphicsCaptureItemType::Unknown((item, _)) => item,
        };

        let _ = item.RemoveClosed(self.capture_closed_event_token);
        self.active = false;
    }
}

impl Drop for GraphicsCaptureApi {
    fn drop(&mut self) {
        self.cleanup();
    }
}
