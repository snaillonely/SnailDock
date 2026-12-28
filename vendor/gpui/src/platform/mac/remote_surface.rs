//! Cross-process macOS `IOSurface` + Metal remote rendering backend for GPUI.
//!
//! Runs GPUI's layout engine, CoreText text system, GCD dispatcher, and Metal renderer inside a
//! stateless, Dock-free, WindowServer-free UI Worker process while Tier 1 (`SnailDockShell`) owns
//! every real `NSWindow`, fullscreen Space, Split View tile, and `NSTextInputClient`.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use core_foundation::base::TCFType;
use core_foundation::runloop::{
    kCFRunLoopCommonModes, CFRunLoopAddTimer, CFRunLoopGetMain, CFRunLoopRemoveTimer, CFRunLoopRun,
    CFRunLoopStop, CFRunLoopTimer, CFRunLoopTimerContext,
};
use futures::channel::oneshot;
use parking_lot::Mutex;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use uuid::Uuid;

use super::events::key_to_native;
use super::metal_renderer::{InstanceBufferPool, MetalRenderer};
use super::{MacDispatcher, MacKeyboardLayout, MacKeyboardMapper, MacTextSystem};
use crate::{
    Action, AnyWindowHandle, AtlasKey, AtlasTextureId, AtlasTile, BackgroundExecutor, Bounds,
    Capslock, ClipboardEntry, ClipboardItem, ClipboardString, CursorStyle, DevicePixels,
    DispatchEventResult, DisplayId, ForegroundExecutor, GpuSpecs, KeyContext, Keymap, Menu,
    MenuItem, Modifiers, OwnedMenu, PathPromptOptions, Pixels, Platform, PlatformAtlas,
    PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformKeyboardLayout,
    PlatformKeyboardMapper, PlatformTextSystem, PlatformWindow, Point, PromptButton, PromptLevel,
    RequestFrameOptions, Scene, Size, Task, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowControlArea, WindowParams, point, px, size,
};

/// Display descriptor supplied by Tier 1 Shell to Tier 2 Worker.
#[derive(Debug, Clone)]
pub struct RemoteDisplaySpec {
    /// macOS `CGDirectDisplayID`.
    pub display_id: u32,
    /// Stable display UUID.
    pub uuid: Uuid,
    /// Logical display bounds in global coordinates.
    pub bounds: Bounds<Pixels>,
    /// Backing pixel scale factor (e.g. `2.0` on Retina).
    pub scale_factor: f32,
    /// Whether this is the primary display.
    pub is_primary: bool,
}

/// Backing pixel surface slot passed from Tier 1 Shell into GPUI's `RemoteMacWindow`.
pub enum RemoteSurfaceSlot {
    /// Zero-copy GPU-backed `IOSurfaceRef` (owned/retained by the caller until slot is replaced).
    IoSurface {
        /// Raw `IOSurfaceRef` pointer (`*mut c_void`).
        ptr: *mut c_void,
        /// Physical pixel width of the bucketed `IOSurface`.
        width: u32,
        /// Physical pixel height of the bucketed `IOSurface`.
        height: u32,
    },
    /// Shared-memory BGRA8 backing used in headless/sandboxed CI environments.
    Shm {
        /// Base address of the mmap'd BGRA8 pixel buffer.
        ptr: *mut u8,
        /// Byte length of the mmap'd buffer.
        len: usize,
        /// Physical pixel width.
        width: u32,
        /// Physical pixel height.
        height: u32,
    },
}

unsafe impl Send for RemoteSurfaceSlot {}
unsafe impl Sync for RemoteSurfaceSlot {}

/// Parameters sent to Tier 1 Shell when GPUI opens a logical window.
#[derive(Debug, Clone)]
pub struct RemoteWindowOpenSpec {
    /// Logical window bounds requested by GPUI.
    pub bounds: Bounds<Pixels>,
    /// Initial window title, if provided.
    pub title: Option<String>,
    /// Whether the window should be shown immediately.
    pub show: bool,
    /// Whether the window should allow user resizing (false for fixed dialogs like About).
    pub is_resizable: bool,
    /// Whether the window should allow minimizing/fullscreening.
    pub is_minimizable: bool,
}

/// Initial state returned by Tier 1 Shell when binding a GPUI window to an existing or newly
/// created Tier 1 `NSWindow`.
pub struct RemoteWindowInit {
    /// Stable window identifier owned by Tier 1 Shell.
    pub window_id: u64,
    /// Current logical window bounds.
    pub bounds: Bounds<Pixels>,
    /// Display backing scale factor.
    pub scale_factor: f32,
    /// Current appearance (dark/light).
    pub appearance: WindowAppearance,
    /// Whether the Tier 1 `NSWindow` is currently active/focused.
    pub is_active: bool,
    /// Whether the Tier 1 `NSWindow` is currently fullscreen.
    pub is_fullscreen: bool,
    /// Display ID hosting this window.
    pub display_id: u32,
    /// Initial swapchain slots (typically 3 bucketed `IOSurface`s).
    pub slots: Vec<RemoteSurfaceSlot>,
    /// Initial resize synchronization token.
    pub resize_token: u64,
}

/// Window lifecycle / chrome action forwarded from GPUI Worker to Tier 1 Shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteBridgeWindowAction {
    /// Bring window to front / activate.
    Activate,
    /// Minimize window to Dock.
    Minimize,
    /// Zoom / maximize window.
    Zoom,
    /// Toggle macOS native fullscreen.
    ToggleFullscreen,
    /// Start native window drag-move.
    StartMove,
}

/// Serializable top-level macOS menu sent from GPUI Worker to Tier 1 Shell.
#[derive(Debug, Clone)]
pub struct RemoteMenuSpec {
    /// Menu bar title.
    pub name: String,
    /// Ordered child items.
    pub items: Vec<RemoteMenuItemSpec>,
}

/// Serializable macOS menu entry sent from GPUI Worker to Tier 1 Shell.
#[derive(Debug, Clone)]
pub enum RemoteMenuItemSpec {
    /// Horizontal menu separator.
    Separator,
    /// Action item identified by an opaque `action_id` mapped inside `RemoteMacPlatform`.
    Action {
        /// Display label.
        name: String,
        /// Index into `RemoteMacPlatform`'s registered action table.
        action_id: u32,
        /// Optional native macOS `keyEquivalent` character string.
        key_equivalent: Option<String>,
        /// Modifier flags paired with `key_equivalent`.
        modifiers: Modifiers,
    },
    /// Nested submenu.
    Submenu(RemoteMenuSpec),
}

/// Transport bridge implemented by Tier 2 `snaildock-ui-worker` to communicate with Tier 1 Shell.
pub trait RemoteSurfaceBridge: Send + Sync + 'static {
    /// Return initial display descriptors provided by Tier 1 Shell.
    fn initial_displays(&self) -> Vec<RemoteDisplaySpec>;
    /// Return initial system appearance provided by Tier 1 Shell.
    fn initial_appearance(&self) -> WindowAppearance;
    /// Bind or open a Tier 1 `NSWindow` and receive its initial swapchain slots.
    fn open_remote_window(&self, spec: RemoteWindowOpenSpec) -> Result<RemoteWindowInit>;
    /// Register an event sink so the bridge IPC thread can push events into this GPUI window.
    fn attach_event_sink(&self, window_id: u64, sink: RemoteWindowEventSink);
    /// Notify Tier 1 Shell that GPU rendering into `slot_index` has completed.
    #[allow(clippy::too_many_arguments)]
    fn frame_ready(
        &self,
        window_id: u64,
        slot_index: u8,
        frame_seq: u64,
        resize_token: u64,
        logical_width: f32,
        logical_height: f32,
        is_first_frame: bool,
    );
    /// Push updated IME focus and caret anchor coordinates to Tier 1 Shell's 0ms local cache.
    fn update_ime_anchor(
        &self,
        window_id: u64,
        focused: bool,
        bounds: Bounds<Pixels>,
        has_marked_text: bool,
    );
    /// Request Tier 1 Shell to update the hardware mouse cursor.
    fn set_cursor_style(&self, style: CursorStyle);
    /// Request Tier 1 Shell to update a window title.
    fn set_window_title(&self, window_id: u64, title: &str);
    /// Notify Tier 1 Shell that a logical window was closed.
    fn close_window(&self, window_id: u64);
    /// Forward a native window action (minimize, zoom, toggle fullscreen, activate).
    fn window_action(&self, window_id: u64, action: RemoteBridgeWindowAction);
    /// Write UTF-8 text to the system clipboard via Tier 1 Shell.
    fn write_clipboard(&self, text: &str);
    /// Read UTF-8 text from the system clipboard (cached or synchronous).
    fn read_clipboard(&self) -> Option<String>;
    /// Ask Tier 1 Shell to open an external URL.
    fn open_url(&self, url: &str);
    /// Ask Tier 1 Shell to reveal a path in Finder.
    fn reveal_path(&self, path: &Path);
    /// Ask Tier 1 Shell to present a native open-file/folder dialog asynchronously.
    fn prompt_for_paths(
        &self,
        _options: PathPromptOptions,
        on_done: Box<dyn FnOnce(Result<Option<Vec<PathBuf>>>) + Send + 'static>,
    ) {
        on_done(Ok(None));
    }
    /// Ask Tier 1 Shell to present a native save-file dialog asynchronously.
    fn prompt_for_new_path(
        &self,
        _directory: &Path,
        _suggested_name: Option<&str>,
        on_done: Box<dyn FnOnce(Result<Option<PathBuf>>) + Send + 'static>,
    ) {
        on_done(Ok(None));
    }
    /// Sync the native macOS application menu bar to Tier 1 Shell.
    fn set_menus(&self, _menus: Vec<RemoteMenuSpec>) {}
    /// Register a callback invoked when the user triggers a native menu item in Tier 1 Shell.
    fn attach_menu_action_handler(&self, _handler: Box<dyn Fn(u32) + Send + Sync>) {}
    /// Notify Tier 1 Shell that GPUI requested application quit.
    fn on_quit(&self);
}

#[derive(Debug, Clone)]
struct RemoteDisplay(RemoteDisplaySpec);

impl PlatformDisplay for RemoteDisplay {
    fn id(&self) -> DisplayId {
        DisplayId(self.0.display_id)
    }

    fn uuid(&self) -> Result<Uuid> {
        Ok(self.0.uuid)
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.0.bounds
    }
}

struct BoundSurfaceSlot {
    raw: RemoteSurfaceSlot,
    metal_texture: Option<metal::Texture>,
}

struct RemoteWindowCallbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    hover_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved: Option<Box<dyn FnMut()>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    hit_test: Option<Box<dyn FnMut() -> Option<WindowControlArea>>>,
    close: Option<Box<dyn FnOnce()>>,
    appearance_changed: Option<Box<dyn FnMut()>>,
    input_handler: Option<PlatformInputHandler>,
}

impl Default for RemoteWindowCallbacks {
    fn default() -> Self {
        Self {
            request_frame: None,
            input: None,
            active_status_change: None,
            hover_status_change: None,
            resize: None,
            moved: None,
            should_close: None,
            hit_test: None,
            close: None,
            appearance_changed: None,
            input_handler: None,
        }
    }
}

struct RemoteWindowShared {
    window_id: u64,
    bounds: Bounds<Pixels>,
    scale_factor: f32,
    appearance: WindowAppearance,
    is_active: bool,
    is_hovered: bool,
    is_fullscreen: bool,
    display_id: u32,
    title: String,
    mouse_position: Point<Pixels>,
    modifiers: Modifiers,
    capslock: Capslock,
    slots: Vec<BoundSurfaceSlot>,
    next_slot_cursor: usize,
    resize_token: u64,
    frame_seq: u64,
    has_marked_text: bool,
    ime_sync_scheduled: bool,
    last_sent_ime: Option<(bool, i32, i32, i32, i32)>,
    renderer: Option<MetalRenderer>,
    callbacks: RemoteWindowCallbacks,
}

struct MainThreadSharedHandle(Arc<Mutex<RemoteWindowShared>>);

// Safety: `RemoteWindowShared` is ONLY ever dereferenced on the macOS main thread
// via GCD `_dispatch_main_q`.
unsafe impl Send for MainThreadSharedHandle {}
unsafe impl Sync for MainThreadSharedHandle {}

impl MainThreadSharedHandle {
    fn inner(&self) -> &Arc<Mutex<RemoteWindowShared>> {
        &self.0
    }
}

impl Clone for MainThreadSharedHandle {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

fn dispatch_on_gcd_main<F: FnOnce() + Send + 'static>(f: F) {
    unsafe extern "C" fn trampoline<F: FnOnce() + Send + 'static>(ctx: *mut c_void) {
        let boxed = unsafe { Box::from_raw(ctx.cast::<F>()) };
        boxed();
    }
    let ctx = Box::into_raw(Box::new(f)).cast::<c_void>();
    unsafe {
        super::dispatcher::dispatch_sys::dispatch_async_f(
            super::dispatcher::dispatch_get_main_queue(),
            ctx,
            Some(trampoline::<F>),
        );
    }
}

/// Schedule a callback strictly on GPUI's macOS GCD main queue (FIFO ordered behind queued inputs).
pub fn dispatch_remote_main_callback<F: FnOnce() + Send + 'static>(f: F) {
    dispatch_on_gcd_main(f);
}

/// Thread-safe handle allowing Tier 2's IPC reader thread to inject events, resizes, IME updates,
/// and VSync frame ticks into a `RemoteMacWindow` on GPUI's main loop.
#[derive(Clone)]
pub struct RemoteWindowEventSink {
    shared: MainThreadSharedHandle,
    bridge: Arc<dyn RemoteSurfaceBridge>,
}

impl RemoteWindowEventSink {
    /// Schedule an arbitrary callback on the GPUI main thread strictly ordered after prior pushes.
    pub fn run_on_main_callback(&self, f: impl FnOnce() + Send + 'static) {
        dispatch_on_gcd_main(f);
    }

    fn run_on_main(
        &self,
        f: impl FnOnce(&Arc<Mutex<RemoteWindowShared>>, &Arc<dyn RemoteSurfaceBridge>) + Send + 'static,
    ) {
        let shared = self.shared.clone();
        let bridge = Arc::clone(&self.bridge);
        dispatch_on_gcd_main(move || {
            f(shared.inner(), &bridge);
        });
    }

    /// Dispatch a `PlatformInput` event onto the GPUI main thread.
    pub fn push_input(&self, input: PlatformInput) {
        self.run_on_main(move |shared, bridge| {
            let fallback_text = match &input {
                PlatformInput::KeyDown(kd)
                    if !kd.keystroke.modifiers.platform
                        && !kd.keystroke.modifiers.control
                        && !kd.keystroke.modifiers.alt
                        && !kd.keystroke.modifiers.function =>
                {
                    kd.keystroke.key_char.as_ref().and_then(|s| {
                        (!s.is_empty() && !s.chars().any(|c| c.is_control())).then(|| s.clone())
                    })
                }
                _ => None,
            };
            let mut cb = {
                let mut st = shared.lock();
                match &input {
                    PlatformInput::MouseDown(e) => {
                        st.mouse_position = e.position;
                        st.modifiers = e.modifiers;
                    }
                    PlatformInput::MouseUp(e) => {
                        st.mouse_position = e.position;
                        st.modifiers = e.modifiers;
                    }
                    PlatformInput::MouseMove(e) => {
                        st.mouse_position = e.position;
                        st.modifiers = e.modifiers;
                    }
                    PlatformInput::ScrollWheel(e) => {
                        st.mouse_position = e.position;
                        st.modifiers = e.modifiers;
                    }
                    PlatformInput::ModifiersChanged(e) => {
                        st.modifiers = e.modifiers;
                        st.capslock = e.capslock;
                    }
                    _ => {}
                }
                st.callbacks.input.take()
            };
            let handled = if let Some(ref mut f) = cb {
                let res = f(input);
                !res.propagate || res.default_prevented
            } else {
                true
            };
            let mut st = shared.lock();
            if st.callbacks.input.is_none() {
                st.callbacks.input = cb;
            }
            // Compatibility fallback for older Tier 1 Shells (< v0.1.150) that forward printable
            // keys as raw `KeyDown` instead of `NSTextInputClient::insertText:replacementRange:`.
            if !handled {
                if let Some(text) = fallback_text {
                    let wid = st.window_id;
                    let mut ih = st.callbacks.input_handler.take();
                    drop(st);
                    if let Some(ref mut handler) = ih {
                        handler.replace_text_in_range(None, &text);
                        if let Some(b) = handler.bounds_for_range(0..0) {
                            bridge.update_ime_anchor(wid, true, b, false);
                        }
                    }
                    let mut st = shared.lock();
                    if st.callbacks.input_handler.is_none() {
                        st.callbacks.input_handler = ih;
                    }
                }
            }
        });
    }

    /// Deliver an IME composition update (`setMarkedText`) onto the GPUI main thread.
    pub fn push_ime_marked_text(&self, text: String, selected: Range<usize>) {
        self.run_on_main(move |shared, bridge| {
            let (wid, mut ih) = {
                let mut st = shared.lock();
                st.has_marked_text = !text.is_empty();
                (st.window_id, st.callbacks.input_handler.take())
            };
            if let Some(ref mut handler) = ih {
                handler.replace_and_mark_text_in_range(None, &text, Some(selected.clone()));
                if let Some(b) = handler.bounds_for_range(selected) {
                    bridge.update_ime_anchor(wid, true, b, !text.is_empty());
                }
            }
            let mut st = shared.lock();
            if st.callbacks.input_handler.is_none() {
                st.callbacks.input_handler = ih;
            }
        });
    }

    /// Deliver committed IME text (`insertText`) onto the GPUI main thread.
    pub fn push_ime_insert_text(&self, text: String) {
        self.run_on_main(move |shared, bridge| {
            let (wid, mut ih) = {
                let mut st = shared.lock();
                st.has_marked_text = false;
                (st.window_id, st.callbacks.input_handler.take())
            };
            if let Some(ref mut handler) = ih {
                handler.replace_text_in_range(None, &text);
                if let Some(b) = handler.bounds_for_range(0..0) {
                    bridge.update_ime_anchor(wid, true, b, false);
                }
            }
            let mut st = shared.lock();
            if st.callbacks.input_handler.is_none() {
                st.callbacks.input_handler = ih;
            }
        });
    }

    /// Deliver IME composition cancel/commit (`unmarkText`).
    pub fn push_ime_unmark(&self) {
        self.run_on_main(move |shared, _| {
            let mut ih = {
                let mut st = shared.lock();
                st.has_marked_text = false;
                st.callbacks.input_handler.take()
            };
            if let Some(ref mut handler) = ih {
                handler.unmark_text();
            }
            let mut st = shared.lock();
            if st.callbacks.input_handler.is_none() {
                st.callbacks.input_handler = ih;
            }
        });
    }

    /// Update logical window size / scale / optional re-allocated bucketed surface slots, then
    /// trigger an immediate GPUI resize + frame render tagged with `resize_token`.
    pub fn push_resize(
        &self,
        logical_size: Size<Pixels>,
        scale_factor: f32,
        resize_token: u64,
        new_slots: Option<Vec<RemoteSurfaceSlot>>,
    ) {
        self.run_on_main(move |shared, _| {
            let (mut on_resize, mut on_frame) = {
                let mut st = shared.lock();
                st.bounds.size = logical_size;
                st.scale_factor = scale_factor.max(1.0);
                st.resize_token = resize_token;
                if let Some(slots) = new_slots {
                    let bound = bind_slots(st.renderer.as_ref(), slots);
                    st.slots = bound;
                    st.next_slot_cursor = 0;
                }
                (st.callbacks.resize.take(), st.callbacks.request_frame.take())
            };
            if let Some(ref mut f) = on_resize {
                f(logical_size, scale_factor.max(1.0));
            }
            if let Some(ref mut f) = on_frame {
                f(RequestFrameOptions {
                    require_presentation: true,
                    force_render: true,
                });
            }
            let mut st = shared.lock();
            if st.callbacks.resize.is_none() {
                st.callbacks.resize = on_resize;
            }
            if st.callbacks.request_frame.is_none() {
                st.callbacks.request_frame = on_frame;
            }
        });
    }

    /// Return the highest `frame_seq` drawn so far for this window.
    pub fn current_frame_seq(&self) -> u64 {
        self.shared.inner().lock().frame_seq
    }

    /// Trigger a GPUI frame tick (driven by Tier 1 Shell's `CVDisplayLink` VSync).
    pub fn push_request_frame(&self, force_render: bool) {
        self.run_on_main(move |shared, _| {
            let mut cb = shared.lock().callbacks.request_frame.take();
            if let Some(ref mut f) = cb {
                f(RequestFrameOptions {
                    require_presentation: force_render,
                    force_render,
                });
            }
            let mut st = shared.lock();
            if st.callbacks.request_frame.is_none() {
                st.callbacks.request_frame = cb;
            }
        });
    }

    /// Notify GPUI of focus/active state change.
    pub fn push_focus(&self, active: bool) {
        self.run_on_main(move |shared, _| {
            let mut cb = {
                let mut st = shared.lock();
                st.is_active = active;
                st.callbacks.active_status_change.take()
            };
            if let Some(ref mut f) = cb {
                f(active);
            }
            let mut st = shared.lock();
            if st.callbacks.active_status_change.is_none() {
                st.callbacks.active_status_change = cb;
            }
        });
    }

    /// Notify GPUI of hover state change.
    pub fn push_hover(&self, hovered: bool) {
        self.run_on_main(move |shared, _| {
            let mut cb = {
                let mut st = shared.lock();
                st.is_hovered = hovered;
                st.callbacks.hover_status_change.take()
            };
            if let Some(ref mut f) = cb {
                f(hovered);
            }
            let mut st = shared.lock();
            if st.callbacks.hover_status_change.is_none() {
                st.callbacks.hover_status_change = cb;
            }
        });
    }

    /// Notify GPUI of macOS appearance (dark/light) change.
    pub fn push_appearance(&self, appearance: WindowAppearance) {
        self.run_on_main(move |shared, _| {
            let mut cb = {
                let mut st = shared.lock();
                st.appearance = appearance;
                st.callbacks.appearance_changed.take()
            };
            if let Some(ref mut f) = cb {
                f();
            }
            let mut st = shared.lock();
            if st.callbacks.appearance_changed.is_none() {
                st.callbacks.appearance_changed = cb;
            }
        });
    }

    /// Notify GPUI of fullscreen state change.
    pub fn push_fullscreen(&self, fullscreen: bool) {
        self.run_on_main(move |shared, _| {
            shared.lock().is_fullscreen = fullscreen;
        });
    }

    /// Notify GPUI that the window moved.
    pub fn push_moved(&self, origin: Point<Pixels>, display_id: u32) {
        self.run_on_main(move |shared, _| {
            let mut cb = {
                let mut st = shared.lock();
                st.bounds.origin = origin;
                st.display_id = display_id;
                st.callbacks.moved.take()
            };
            if let Some(ref mut f) = cb {
                f();
            }
            let mut st = shared.lock();
            if st.callbacks.moved.is_none() {
                st.callbacks.moved = cb;
            }
        });
    }

    /// Notify GPUI that the user clicked close on the Tier 1 `NSWindow`.
    pub fn push_close_requested(&self) {
        self.run_on_main(move |shared, _| {
            let mut should_cb = shared.lock().callbacks.should_close.take();
            let allow = should_cb.as_mut().map_or(true, |f| f());
            {
                let mut st = shared.lock();
                if st.callbacks.should_close.is_none() {
                    st.callbacks.should_close = should_cb;
                }
            }
            if allow {
                let close_cb = shared.lock().callbacks.close.take();
                if let Some(f) = close_cb {
                    f();
                }
            }
        });
    }
}

fn bind_slots(
    renderer: Option<&MetalRenderer>,
    slots: Vec<RemoteSurfaceSlot>,
) -> Vec<BoundSurfaceSlot> {
    slots
        .into_iter()
        .map(|raw| {
            let metal_texture = match (&raw, renderer) {
                (RemoteSurfaceSlot::IoSurface { ptr, width, height }, Some(r)) => {
                    r.texture_from_iosurface(*ptr, *width, *height)
                }
                _ => None,
            };
            BoundSurfaceSlot { raw, metal_texture }
        })
        .collect()
}

/// Dummy fallback atlas when running in a headless sandbox with no Metal device.
struct FallbackAtlas(AtomicU64);

impl PlatformAtlas for FallbackAtlas {
    fn get_or_insert_with<'a>(
        &self,
        _key: &AtlasKey,
        _build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>>,
    ) -> Result<Option<AtlasTile>> {
        let id = self.0.fetch_add(1, Ordering::Relaxed) as u32 + 1;
        Ok(Some(AtlasTile {
            texture_id: AtlasTextureId {
                index: id,
                kind: crate::AtlasTextureKind::Monochrome,
            },
            tile_id: crate::TileId(id),
            padding: 0,
            bounds: Bounds::new(point(DevicePixels(0), DevicePixels(0)), size(DevicePixels(1), DevicePixels(1))),
        }))
    }

    fn remove(&self, _key: &AtlasKey) {}
}

struct RemoteMacWindow {
    shared: Arc<Mutex<RemoteWindowShared>>,
    bridge: Arc<dyn RemoteSurfaceBridge>,
    displays: Arc<Mutex<Vec<RemoteDisplaySpec>>>,
    fallback_atlas: Arc<dyn PlatformAtlas>,
}

impl HasWindowHandle for RemoteMacWindow {
    fn window_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::Unavailable)
    }
}

impl HasDisplayHandle for RemoteMacWindow {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::Unavailable)
    }
}

impl Drop for RemoteMacWindow {
    fn drop(&mut self) {
        let wid = self.shared.lock().window_id;
        self.bridge.close_window(wid);
    }
}

impl PlatformWindow for RemoteMacWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.shared.lock().bounds
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn window_bounds(&self) -> WindowBounds {
        let st = self.shared.lock();
        if st.is_fullscreen {
            WindowBounds::Fullscreen(st.bounds)
        } else {
            WindowBounds::Windowed(st.bounds)
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        self.shared.lock().bounds.size
    }

    fn resize(&mut self, sz: Size<Pixels>) {
        self.shared.lock().bounds.size = sz;
    }

    fn scale_factor(&self) -> f32 {
        self.shared.lock().scale_factor
    }

    fn appearance(&self) -> WindowAppearance {
        self.shared.lock().appearance
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let did = self.shared.lock().display_id;
        let ds = self.displays.lock();
        ds.iter()
            .find(|d| d.display_id == did)
            .or_else(|| ds.first())
            .cloned()
            .map(|d| Rc::new(RemoteDisplay(d)) as Rc<dyn PlatformDisplay>)
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.shared.lock().mouse_position
    }

    fn modifiers(&self) -> Modifiers {
        self.shared.lock().modifiers
    }

    fn capslock(&self) -> Capslock {
        self.shared.lock().capslock
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.shared.lock().callbacks.input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.shared.lock().callbacks.input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self) {
        let wid = self.shared.lock().window_id;
        self.bridge
            .window_action(wid, RemoteBridgeWindowAction::Activate);
    }

    fn is_active(&self) -> bool {
        self.shared.lock().is_active
    }

    fn is_hovered(&self) -> bool {
        self.shared.lock().is_hovered
    }

    fn set_title(&mut self, title: &str) {
        let wid = {
            let mut st = self.shared.lock();
            st.title = title.to_string();
            st.window_id
        };
        self.bridge.set_window_title(wid, title);
    }

    fn get_title(&self) -> String {
        self.shared.lock().title.clone()
    }

    fn set_background_appearance(&self, _background_appearance: WindowBackgroundAppearance) {}

    fn minimize(&self) {
        let wid = self.shared.lock().window_id;
        self.bridge
            .window_action(wid, RemoteBridgeWindowAction::Minimize);
    }

    fn zoom(&self) {
        let wid = self.shared.lock().window_id;
        self.bridge
            .window_action(wid, RemoteBridgeWindowAction::Zoom);
    }

    fn toggle_fullscreen(&self) {
        let wid = self.shared.lock().window_id;
        self.bridge
            .window_action(wid, RemoteBridgeWindowAction::ToggleFullscreen);
    }

    fn is_fullscreen(&self) -> bool {
        self.shared.lock().is_fullscreen
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.shared.lock().callbacks.request_frame = Some(callback);
        // Kick off Frame 0 on the next main-queue turn (after `App::open_window` finishes
        // mounting the root view) so both initial Active boot and Shadow hot-swap warmup render
        // immediately without waiting for an external VSync tick.
        let shared = MainThreadSharedHandle(Arc::clone(&self.shared));
        dispatch_on_gcd_main(move || {
            let mut cb = shared.inner().lock().callbacks.request_frame.take();
            if let Some(ref mut f) = cb {
                f(RequestFrameOptions {
                    require_presentation: true,
                    force_render: true,
                });
            }
            let mut st = shared.inner().lock();
            if st.callbacks.request_frame.is_none() {
                st.callbacks.request_frame = cb;
            }
        });
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        self.shared.lock().callbacks.input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.shared.lock().callbacks.active_status_change = Some(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.shared.lock().callbacks.hover_status_change = Some(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.shared.lock().callbacks.resize = Some(callback);
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.shared.lock().callbacks.moved = Some(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.shared.lock().callbacks.should_close = Some(callback);
    }

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.shared.lock().callbacks.hit_test = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.shared.lock().callbacks.close = Some(callback);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.shared.lock().callbacks.appearance_changed = Some(callback);
    }

    fn draw(&self, scene: &Scene) {
        self.schedule_ime_anchor_sync();
        let mut st = self.shared.lock();
        let wid = st.window_id;
        let logical_w = f32::from(st.bounds.size.width).max(1.0);
        let logical_h = f32::from(st.bounds.size.height).max(1.0);
        let scale = st.scale_factor.max(1.0);
        let viewport_size = size(
            DevicePixels((logical_w * scale).ceil() as i32),
            DevicePixels((logical_h * scale).ceil() as i32),
        );
        st.frame_seq = st.frame_seq.saturating_add(1);
        let frame_seq = st.frame_seq;
        let is_first_frame = frame_seq == 1;
        let resize_token = st.resize_token;
        let slot_count = st.slots.len();
        if slot_count == 0 {
            let bridge = Arc::clone(&self.bridge);
            drop(st);
            bridge.frame_ready(
                wid,
                0,
                frame_seq,
                resize_token,
                logical_w,
                logical_h,
                is_first_frame,
            );
            return;
        }
        let slot_idx = st.next_slot_cursor % slot_count;
        st.next_slot_cursor = st.next_slot_cursor.wrapping_add(1);
        let bridge = Arc::clone(&self.bridge);

        let target_tex = st.slots[slot_idx].metal_texture.clone();
        if let (Some(tex), Some(renderer)) = (target_tex, st.renderer.as_mut()) {
            let max_w = tex.width().min(i32::MAX as u64) as i32;
            let max_h = tex.height().min(i32::MAX as u64) as i32;
            let clamped_viewport = size(
                DevicePixels(viewport_size.width.0.clamp(1, max_w.max(1))),
                DevicePixels(viewport_size.height.0.clamp(1, max_h.max(1))),
            );
            let notify = Box::new(move || {
                bridge.frame_ready(
                    wid,
                    slot_idx as u8,
                    frame_seq,
                    resize_token,
                    logical_w,
                    logical_h,
                    is_first_frame,
                );
            });
            renderer.draw_to_texture(scene, &tex, clamped_viewport, true, Some(notify));
            return;
        }
        if matches!(st.slots[slot_idx].raw, RemoteSurfaceSlot::IoSurface { .. }) {
            log::error!(
                "RemoteMacWindow::draw: IOSurface slot {} has no bound Metal texture (renderer={})",
                slot_idx,
                st.renderer.is_some()
            );
        }

        // Software / headless Shm fallback (writes deterministic frame signature so CI can verify pixel handoff).
        if let RemoteSurfaceSlot::Shm { ptr, len, .. } = st.slots[slot_idx].raw {
            if !ptr.is_null() && len >= 16 {
                let mut stamp = [0u8; 16];
                stamp[..8].copy_from_slice(&frame_seq.to_le_bytes());
                stamp[8..16].copy_from_slice(&wid.to_le_bytes());
                unsafe { std::ptr::copy_nonoverlapping(stamp.as_ptr(), ptr, 16) };
            }
        }
        drop(st);
        bridge.frame_ready(
            wid,
            slot_idx as u8,
            frame_seq,
            resize_token,
            logical_w,
            logical_h,
            is_first_frame,
        );
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        let st = self.shared.lock();
        if let Some(ref r) = st.renderer {
            r.sprite_atlas().clone()
        } else {
            Arc::clone(&self.fallback_atlas)
        }
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let (wid, focused, has_marked) = {
            let mut st = self.shared.lock();
            let focused = st.callbacks.input_handler.is_some();
            let key = (
                focused,
                f32::from(bounds.origin.x).round() as i32,
                f32::from(bounds.origin.y).round() as i32,
                f32::from(bounds.size.width).round() as i32,
                f32::from(bounds.size.height).round() as i32,
            );
            st.last_sent_ime = Some(key);
            (st.window_id, focused, st.has_marked_text)
        };
        self.bridge
            .update_ime_anchor(wid, focused, bounds, has_marked);
    }

    fn remote_window_id(&self) -> Option<u64> {
        Some(self.shared.lock().window_id)
    }
}

impl RemoteMacWindow {
    /// Schedule a post-frame GCD main-queue sync of the active `PlatformInputHandler` focus state
    /// and caret bounds to Tier 1 Shell (strictly outside `Window::draw`'s `App` borrow).
    fn schedule_ime_anchor_sync(&self) {
        {
            let mut st = self.shared.lock();
            if st.ime_sync_scheduled {
                return;
            }
            st.ime_sync_scheduled = true;
        }
        let shared = MainThreadSharedHandle(Arc::clone(&self.shared));
        let bridge = Arc::clone(&self.bridge);
        dispatch_on_gcd_main(move || {
            let (wid, has_marked, mut ih) = {
                let mut st = shared.inner().lock();
                st.ime_sync_scheduled = false;
                (
                    st.window_id,
                    st.has_marked_text,
                    st.callbacks.input_handler.take(),
                )
            };
            let (focused, bounds) = if let Some(ref mut handler) = ih {
                let b = handler.bounds_for_range(0..0).unwrap_or_else(|| {
                    Bounds::from_corners(point(px(24.0), px(64.0)), point(px(32.0), px(86.0)))
                });
                (true, b)
            } else {
                (false, Bounds::default())
            };
            let should_send = {
                let mut st = shared.inner().lock();
                if st.callbacks.input_handler.is_none() {
                    st.callbacks.input_handler = ih;
                }
                let key = (
                    focused,
                    f32::from(bounds.origin.x).round() as i32,
                    f32::from(bounds.origin.y).round() as i32,
                    f32::from(bounds.size.width).round() as i32,
                    f32::from(bounds.size.height).round() as i32,
                );
                if st.last_sent_ime != Some(key) {
                    st.last_sent_ime = Some(key);
                    true
                } else {
                    false
                }
            };
            if should_send {
                bridge.update_ime_anchor(wid, focused, bounds, has_marked);
            }
        });
    }
}

thread_local! {
    static MAIN_MENU_ACTION_CB: RefCell<Option<Box<dyn FnMut(&dyn Action)>>> = const { RefCell::new(None) };
    static MAIN_QUIT_CB: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

fn convert_menu_item_spec(
    item: &MenuItem,
    actions: &mut Vec<Box<dyn Action>>,
    keymap: &Keymap,
) -> Option<RemoteMenuItemSpec> {
    static DEFAULT_CONTEXT: std::sync::OnceLock<Vec<KeyContext>> = std::sync::OnceLock::new();
    match item {
        MenuItem::Separator => Some(RemoteMenuItemSpec::Separator),
        MenuItem::Action { name, action, .. } => {
            let ctxs = DEFAULT_CONTEXT.get_or_init(|| {
                let mut workspace_context = KeyContext::new_with_defaults();
                workspace_context.add("Workspace");
                let mut pane_context = KeyContext::new_with_defaults();
                pane_context.add("Pane");
                let mut editor_context = KeyContext::new_with_defaults();
                editor_context.add("Editor");
                pane_context.extend(&editor_context);
                workspace_context.extend(&pane_context);
                vec![workspace_context]
            });
            let mut first_binding = None;
            let mut matched_binding = None;
            for b in keymap.bindings_for_action(action.as_ref()) {
                if first_binding.is_none() {
                    first_binding = Some(b);
                }
                if b.predicate().is_none_or(|p| p.eval(ctxs)) {
                    matched_binding = Some(b);
                    break;
                }
            }
            let binding = matched_binding.or(first_binding);
            let (key_equivalent, modifiers) = binding
                .map(|b| b.keystrokes())
                .filter(|ks| ks.len() == 1)
                .map(|ks| {
                    let ks0 = &ks[0];
                    (
                        Some(key_to_native(ks0.key()).into_owned()),
                        *ks0.modifiers(),
                    )
                })
                .unwrap_or_else(|| (None, Modifiers::none()));
            let action_id = actions.len() as u32;
            actions.push(action.boxed_clone());
            Some(RemoteMenuItemSpec::Action {
                name: name.to_string(),
                action_id,
                key_equivalent,
                modifiers,
            })
        }
        MenuItem::Submenu(sub) => Some(RemoteMenuItemSpec::Submenu(convert_menu_spec(
            sub, actions, keymap,
        ))),
        MenuItem::SystemMenu(os_menu) => Some(RemoteMenuItemSpec::Submenu(RemoteMenuSpec {
            name: os_menu.name.to_string(),
            items: Vec::new(),
        })),
    }
}

fn convert_menu_spec(
    menu: &Menu,
    actions: &mut Vec<Box<dyn Action>>,
    keymap: &Keymap,
) -> RemoteMenuSpec {
    RemoteMenuSpec {
        name: menu.name.to_string(),
        items: menu
            .items
            .iter()
            .filter_map(|it| convert_menu_item_spec(it, actions, keymap))
            .collect(),
    }
}

/// Dock-free, WindowServer-free GPUI `Platform` backed by Tier 1 Shell over `RemoteSurfaceBridge`.
pub(crate) struct RemoteMacPlatform {
    bridge: Arc<dyn RemoteSurfaceBridge>,
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<MacTextSystem>,
    displays: Arc<Mutex<Vec<RemoteDisplaySpec>>>,
    instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
    menu_actions: Arc<Mutex<Vec<Box<dyn Action>>>>,
    menus: RefCell<Option<Vec<OwnedMenu>>>,
    on_reopen: RefCell<Option<Box<dyn FnMut()>>>,
    on_open_urls: RefCell<Option<Box<dyn FnMut(Vec<String>)>>>,
    quitting: AtomicBool,
}

impl RemoteMacPlatform {
    pub(crate) fn new(bridge: Arc<dyn RemoteSurfaceBridge>) -> Self {
        let dispatcher = Arc::new(MacDispatcher);
        let displays = Arc::new(Mutex::new(bridge.initial_displays()));
        let menu_actions: Arc<Mutex<Vec<Box<dyn Action>>>> = Arc::new(Mutex::new(Vec::new()));
        let actions_for_cb = Arc::clone(&menu_actions);
        bridge.attach_menu_action_handler(Box::new(move |action_id| {
            let actions = Arc::clone(&actions_for_cb);
            dispatch_on_gcd_main(move || {
                let action = actions
                    .lock()
                    .get(action_id as usize)
                    .map(|a| a.boxed_clone());
                if let Some(action) = action {
                    let mut cb = MAIN_MENU_ACTION_CB.with(|cell| cell.borrow_mut().take());
                    if let Some(ref mut f) = cb {
                        f(action.as_ref());
                    }
                    MAIN_MENU_ACTION_CB.with(|cell| {
                        let mut slot = cell.borrow_mut();
                        if slot.is_none() {
                            *slot = cb;
                        }
                    });
                }
            });
        }));
        Self {
            bridge,
            background_executor: BackgroundExecutor::new(dispatcher.clone()),
            foreground_executor: ForegroundExecutor::new(dispatcher),
            text_system: Arc::new(MacTextSystem::new()),
            displays,
            instance_buffer_pool: Arc::new(Mutex::new(InstanceBufferPool::default())),
            menu_actions,
            menus: RefCell::new(None),
            on_reopen: RefCell::new(None),
            on_open_urls: RefCell::new(None),
            quitting: AtomicBool::new(false),
        }
    }
}

impl Platform for RemoteMacPlatform {
    fn background_executor(&self) -> BackgroundExecutor {
        self.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        // Pump GCD main queue via CFRunLoopRun WITHOUT creating an NSApplication or Dock icon.
        // Attach a distant-future repeating keepalive timer so `CFRunLoopRun()` never returns
        // prematurely with `kCFRunLoopRunFinished` when the worker is temporarily idle.
        extern "C" fn keepalive_cb(
            _timer: core_foundation::runloop::CFRunLoopTimerRef,
            _info: *mut c_void,
        ) {
        }
        let mut ctx = CFRunLoopTimerContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        let keepalive = CFRunLoopTimer::new(
            f64::MAX / 4.0,
            60.0 * 60.0 * 24.0 * 365.0,
            0,
            0,
            keepalive_cb,
            &mut ctx,
        );
        unsafe {
            CFRunLoopAddTimer(
                CFRunLoopGetMain(),
                keepalive.as_concrete_TypeRef(),
                kCFRunLoopCommonModes,
            );
        }
        on_finish_launching();
        unsafe { CFRunLoopRun() };
        unsafe {
            CFRunLoopRemoveTimer(
                CFRunLoopGetMain(),
                keepalive.as_concrete_TypeRef(),
                kCFRunLoopCommonModes,
            );
        }
    }

    fn quit(&self) {
        if self.quitting.swap(true, Ordering::AcqRel) {
            return;
        }
        // Dispatch asynchronously on the GCD main queue (matching native `MacPlatform::quit`),
        // because `cx.quit()` is almost always called while holding a mutable borrow of `AppCell`.
        // Running `MAIN_QUIT_CB` (`cx.borrow_mut().shutdown()`) synchronously would panic with
        // `RefCell already borrowed` and abort before `bridge.on_quit()` can notify Tier 1 Shell.
        let bridge = Arc::clone(&self.bridge);
        dispatch_on_gcd_main(move || {
            if let Some(mut cb) = MAIN_QUIT_CB.with(|cell| cell.borrow_mut().take()) {
                cb();
            }
            bridge.on_quit();
            unsafe { CFRunLoopStop(CFRunLoopGetMain()) };
        });
    }

    fn restart(&self, _binary_path: Option<PathBuf>) {}

    fn activate(&self, _ignoring_other_apps: bool) {}

    fn hide(&self) {}

    fn hide_other_apps(&self) {}

    fn unhide_other_apps(&self) {}

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.displays
            .lock()
            .iter()
            .cloned()
            .map(|d| Rc::new(RemoteDisplay(d)) as Rc<dyn PlatformDisplay>)
            .collect()
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let ds = self.displays.lock();
        ds.iter()
            .find(|d| d.is_primary)
            .or_else(|| ds.first())
            .cloned()
            .map(|d| Rc::new(RemoteDisplay(d)) as Rc<dyn PlatformDisplay>)
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        None
    }

    fn open_window(
        &self,
        _handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        let title = options
            .titlebar
            .as_ref()
            .and_then(|t| t.title.as_ref().map(|s| s.to_string()));
        let init = self.bridge.open_remote_window(RemoteWindowOpenSpec {
            bounds: options.bounds,
            title: title.clone(),
            show: options.show,
            is_resizable: options.is_resizable,
            is_minimizable: options.is_minimizable,
        })?;

        let renderer = MetalRenderer::try_new(Arc::clone(&self.instance_buffer_pool));
        let slots = bind_slots(renderer.as_ref(), init.slots);
        let shared = Arc::new(Mutex::new(RemoteWindowShared {
            window_id: init.window_id,
            bounds: init.bounds,
            scale_factor: init.scale_factor.max(1.0),
            appearance: init.appearance,
            is_active: init.is_active,
            is_hovered: false,
            is_fullscreen: init.is_fullscreen,
            display_id: init.display_id,
            title: title.unwrap_or_default(),
            mouse_position: point(px(0.0), px(0.0)),
            modifiers: Modifiers::none(),
            capslock: Capslock::default(),
            slots,
            next_slot_cursor: 0,
            resize_token: init.resize_token,
            frame_seq: 0,
            has_marked_text: false,
            ime_sync_scheduled: false,
            last_sent_ime: None,
            renderer,
            callbacks: RemoteWindowCallbacks::default(),
        }));
        let sink = RemoteWindowEventSink {
            shared: MainThreadSharedHandle(Arc::clone(&shared)),
            bridge: Arc::clone(&self.bridge),
        };
        self.bridge.attach_event_sink(init.window_id, sink);

        Ok(Box::new(RemoteMacWindow {
            shared,
            bridge: Arc::clone(&self.bridge),
            displays: Arc::clone(&self.displays),
            fallback_atlas: Arc::new(FallbackAtlas(AtomicU64::new(1))),
        }))
    }

    fn window_appearance(&self) -> WindowAppearance {
        self.bridge.initial_appearance()
    }

    fn open_url(&self, url: &str) {
        self.bridge.open_url(url);
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        *self.on_open_urls.borrow_mut() = Some(callback);
    }

    fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let (tx, rx) = oneshot::channel();
        self.bridge.prompt_for_paths(
            options,
            Box::new(move |res| {
                let _ = tx.send(res);
            }),
        );
        rx
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let (tx, rx) = oneshot::channel();
        self.bridge.prompt_for_new_path(
            directory,
            suggested_name,
            Box::new(move |res| {
                let _ = tx.send(res);
            }),
        );
        rx
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        true
    }

    fn reveal_path(&self, path: &Path) {
        self.bridge.reveal_path(path);
    }

    fn open_with_system(&self, path: &Path) {
        self.bridge.reveal_path(path);
    }

    fn on_quit(&self, callback: Box<dyn FnMut()>) {
        MAIN_QUIT_CB.with(|cell| {
            *cell.borrow_mut() = Some(callback);
        });
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        *self.on_reopen.borrow_mut() = Some(callback);
    }

    fn set_menus(&self, menus: Vec<Menu>, keymap: &Keymap) {
        let mut actions = Vec::new();
        let remote_menus: Vec<RemoteMenuSpec> = menus
            .iter()
            .map(|m| convert_menu_spec(m, &mut actions, keymap))
            .collect();
        *self.menu_actions.lock() = actions;
        *self.menus.borrow_mut() = Some(menus.into_iter().map(|m| m.owned()).collect());
        self.bridge.set_menus(remote_menus);
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        self.menus.borrow().clone()
    }

    fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {}

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        MAIN_MENU_ACTION_CB.with(|cell| {
            *cell.borrow_mut() = Some(callback);
        });
    }

    fn on_will_open_app_menu(&self, _callback: Box<dyn FnMut()>) {}

    fn on_validate_app_menu_command(&self, _callback: Box<dyn FnMut(&dyn Action) -> bool>) {}

    fn compositor_name(&self) -> &'static str {
        "SnailDock-IOSurface-Remote"
    }

    fn app_path(&self) -> Result<PathBuf> {
        Ok(std::env::current_exe()?)
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        let exe = std::env::current_exe()?;
        Ok(exe.parent().unwrap_or_else(|| Path::new(".")).join(name))
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        self.bridge.set_cursor_style(style);
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        true
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        if let Some(text) = item.text() {
            self.bridge.write_clipboard(&text);
        }
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        let text = self.bridge.read_clipboard()?;
        Some(ClipboardItem {
            entries: vec![ClipboardEntry::String(ClipboardString::new(text))],
        })
    }

    fn write_credentials(&self, _url: &str, _username: &str, _password: &[u8]) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn read_credentials(&self, _url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        Task::ready(Ok(None))
    }

    fn delete_credentials(&self, _url: &str) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(MacKeyboardLayout::new())
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        let layout = MacKeyboardLayout::new();
        Rc::new(MacKeyboardMapper::new(layout.id()))
    }

    fn on_keyboard_layout_change(&self, _callback: Box<dyn FnMut()>) {}
}
