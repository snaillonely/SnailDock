//! Native macOS AppKit Immortal Window Host for Tier 1 (`SnailDockShell`).
//!
//! Owns every real `NSWindow`, macOS Native Fullscreen Space, Split View tile, non-native
//! borderless fullscreen mode, `CALayer` backed directly by cross-process `IOSurface`, 0ms local
//! `NSTextInputClient` IME anchor cache, and declarative `WKWebView` preview subviews.

#[cfg(target_os = "macos")]
pub mod imp {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};

    use anyhow::Result;
    use snaildock_domain::{
        RemoteCursorStyle, RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent, RemoteMenu,
        RemoteMenuItem, RemoteModifiers, RemoteMouseButton, RemoteWindowAction,
        RemoteWindowDescriptor, ShellRelaunchState,
    };
    use snaildock_sys::SharedPixelSurface;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
    use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSCursor,
        NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSModalResponse, NSModalResponseOK,
        NSOpenPanel, NSPasteboard, NSSavePanel, NSScreen, NSTextInputClient, NSView, NSWindow,
        NSWindowCollectionBehavior as Coll, NSWindowStyleMask as Mask, NSWindowTitleVisibility,
    };
    use objc2_foundation::{
        NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSNotification, NSNumber,
        NSPoint, NSRange, NSRangePointer, NSRect, NSSize, NSString, NSTimer, NSUInteger,
        NSUserDefaults, NSURL,
    };
    use parking_lot::Mutex;

    use crate::orchestrator::{ShellOrchestrator, ShellPresenter};
    use crate::relay::HandoffRelayMode;

    #[derive(Debug, Clone, Default)]
    struct CachedImeAnchor {
        focused: bool,
        caret_x: f32,
        caret_y: f32,
        caret_w: f32,
        caret_h: f32,
        has_marked_text: bool,
        marked_utf16_len: usize,
        marked_sel_loc: usize,
        marked_sel_len: usize,
    }

    struct HostedWindowRecord {
        descriptor: RemoteWindowDescriptor,
        nswindow_ptr: usize,
        surface_view_ptr: usize,
        delegate_ptr: usize,
        presented_surface: Option<Arc<SharedPixelSurface>>,
        presented_logical_size: (f32, f32),
        presented_scale: f32,
        /// Monotonic presentation epoch fencing async main-thread CALayer commits (R05).
        present_epoch: u64,
        ime_anchor: CachedImeAnchor,
        pre_borderless_frame: Option<NSRect>,
        pre_fullscreen_frame: Option<NSRect>,
        last_display_uuid: Option<String>,
        pending_deferred_fullscreen: bool,
        deferred_fullscreen_target_frame: Option<NSRect>,
    }

    struct MacHostState {
        orchestrator: Option<ShellOrchestrator>,
        windows: HashMap<u64, HostedWindowRecord>,
        view_to_wid: HashMap<usize, u64>,
        win_to_wid: HashMap<usize, u64>,
        next_wid: AtomicU64,
        ime_consumed_current_keydown: bool,
        ime_do_command_called: bool,
        fast_exit_fullscreen_for_shell_upgrade: bool,
        fast_enter_fullscreen_for_shell_upgrade: bool,
        cover_win_ptr: usize,
        cover_timer_ptr: usize,
        app_delegate_ptr: usize,
        menu_target_ptr: usize,
    }

    static HOST_STATE: OnceLock<Mutex<MacHostState>> = OnceLock::new();

    fn host_state() -> &'static Mutex<MacHostState> {
        HOST_STATE.get_or_init(|| {
            Mutex::new(MacHostState {
                orchestrator: None,
                windows: HashMap::new(),
                view_to_wid: HashMap::new(),
                win_to_wid: HashMap::new(),
                next_wid: AtomicU64::new(1),
                ime_consumed_current_keydown: false,
                ime_do_command_called: false,
                fast_exit_fullscreen_for_shell_upgrade: false,
                fast_enter_fullscreen_for_shell_upgrade: false,
                cover_win_ptr: 0,
                cover_timer_ptr: 0,
                app_delegate_ptr: 0,
                menu_target_ptr: 0,
            })
        })
    }

    fn ns(s: &str) -> Retained<NSString> {
        NSString::from_str(s)
    }

    fn nsscreen_cg_id(s: &NSScreen) -> Option<u32> {
        let obj = s.deviceDescription().objectForKey(&ns("NSScreenNumber"))?;
        let id = obj.downcast_ref::<NSNumber>()?.unsignedIntValue();
        (id != 0).then_some(id)
    }

    fn nsscreen_uuid(s: &NSScreen) -> Option<String> {
        snaildock_platform::macos_display_uuid_for_cg_id(nsscreen_cg_id(s)?)
    }

    fn rects_meaningfully_intersect(a: NSRect, b: NSRect) -> bool {
        let ix0 = a.origin.x.max(b.origin.x);
        let iy0 = a.origin.y.max(b.origin.y);
        let ix1 = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
        let iy1 = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
        (ix1 - ix0) >= 120.0 && (iy1 - iy0) >= 80.0
    }

    fn clamp_rect_into_visible(r: NSRect, vf: NSRect) -> NSRect {
        let cw = r.size.width.clamp(480.0, vf.size.width.max(480.0));
        let ch = r.size.height.clamp(360.0, vf.size.height.max(360.0));
        let cx = r
            .origin
            .x
            .clamp(vf.origin.x, (vf.origin.x + vf.size.width - cw).max(vf.origin.x));
        let cy = r
            .origin
            .y
            .clamp(vf.origin.y, (vf.origin.y + vf.size.height - ch).max(vf.origin.y));
        NSRect::new(NSPoint::new(cx, cy), NSSize::new(cw, ch))
    }

    fn centered_rect_in_visible(width: f64, height: f64, vf: NSRect) -> NSRect {
        let cw = width.clamp(320.0, vf.size.width.max(320.0));
        let ch = height.clamp(240.0, vf.size.height.max(240.0));
        let cx = vf.origin.x + (vf.size.width - cw) * 0.5;
        let cy = vf.origin.y + (vf.size.height - ch) * 0.5;
        NSRect::new(NSPoint::new(cx, cy), NSSize::new(cw, ch))
    }

    fn display_index_for_screen(mtm: MainThreadMarker, scr: &NSScreen) -> Option<usize> {
        let target_cg = nsscreen_cg_id(scr);
        let screens = NSScreen::screens(mtm);
        for idx in 0..screens.count() {
            let candidate = screens.objectAtIndex(idx);
            if target_cg.is_some() && nsscreen_cg_id(&candidate) == target_cg {
                return Some(idx);
            }
        }
        None
    }

    fn current_dark_mode() -> bool {
        NSUserDefaults::standardUserDefaults()
            .stringForKey(&ns("AppleInterfaceStyle"))
            .is_some_and(|s| s.to_string().eq_ignore_ascii_case("Dark"))
    }

    fn modifiers_from_flags(flags: NSEventModifierFlags) -> RemoteModifiers {
        RemoteModifiers {
            control: flags.contains(NSEventModifierFlags::Control),
            alt: flags.contains(NSEventModifierFlags::Option),
            shift: flags.contains(NSEventModifierFlags::Shift),
            platform: flags.contains(NSEventModifierFlags::Command),
            function: flags.contains(NSEventModifierFlags::Function),
        }
    }

    fn map_macos_key_event(event: &NSEvent) -> (String, Option<String>, RemoteModifiers) {
        let mut mods = modifiers_from_flags(event.modifierFlags());
        let raw_chars = event.characters().map(|s| s.to_string());
        let raw_unmod = event
            .charactersIgnoringModifiers()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let first_u16 = raw_unmod.chars().next().map(|c| c as u16);
        let mut key_char: Option<String> = None;

        // macOS sets NSEventModifierFlagFunction on arrow/function keys; clear it for standard nav/F keys
        // so GPUI keybinding matching behaves identically to native MacWindow (`events.rs`).
        if first_u16.is_some_and(|ch| (0xF700..=0xF747).contains(&ch)) {
            mods.function = false;
        }

        let key = match first_u16 {
            Some(0x0020) => {
                key_char = Some(" ".to_string());
                "space".to_string()
            }
            Some(0x0009) => {
                key_char = Some("\t".to_string());
                "tab".to_string()
            }
            Some(0x0019) => "tab".to_string(), // Shift+Tab (NSBackTabCharacter)
            Some(0x000D) | Some(0x0003) => {
                key_char = Some("\n".to_string());
                "enter".to_string()
            }
            Some(0x007F) | Some(0x0008) => "backspace".to_string(),
            Some(0x001B) => "escape".to_string(),
            Some(0xF700) => "up".to_string(),
            Some(0xF701) => "down".to_string(),
            Some(0xF702) => "left".to_string(),
            Some(0xF703) => "right".to_string(),
            Some(0xF728) => "delete".to_string(),
            Some(0xF729) => "home".to_string(),
            Some(0xF72B) => "end".to_string(),
            Some(0xF72C) => "pageup".to_string(),
            Some(0xF72D) => "pagedown".to_string(),
            Some(0xF746) => "insert".to_string(),
            Some(c @ 0xF704..=0xF726) => format!("f{}", (c - 0xF704) + 1),
            _ => {
                if !mods.control && !mods.platform && !mods.function {
                    key_char = raw_chars.clone();
                }
                if raw_unmod.len() == 1 && raw_unmod.is_ascii() {
                    let b = raw_unmod.as_bytes()[0];
                    if b.is_ascii_uppercase() {
                        (b as char).to_ascii_lowercase().to_string()
                    } else {
                        raw_unmod
                    }
                } else {
                    raw_unmod
                }
            }
        };
        (key, key_char, mods)
    }

    fn dispatch_to_orch(wid: u64, ev: RemoteInputEvent) {
        let orch = host_state().lock().orchestrator.clone();
        if let Some(o) = orch {
            o.dispatch_input(wid, ev);
        }
    }

    fn view_window_id(view: &NSView) -> Option<u64> {
        let ptr = (view as *const NSView) as usize;
        host_state().lock().view_to_wid.get(&ptr).copied()
    }

    fn event_point_in_view(view: &NSView, event: &NSEvent) -> (f32, f32) {
        let loc = event.locationInWindow();
        let pt = view.convertPoint_fromView(loc, None);
        let h = view.bounds().size.height;
        (pt.x as f32, (h - pt.y).max(0.0) as f32)
    }

    define_class!(
        /// Layer-backed AppKit `NSView` that composites cross-process `IOSurface` frames directly
        /// on `CALayer.contents` and implements `NSTextInputClient` with 0ms local IME anchor cache.
        #[unsafe(super(NSView))]
        #[name = "SnailDockShellSurfaceView"]
        struct ShellSurfaceView;

        impl ShellSurfaceView {
            #[unsafe(method(acceptsFirstResponder))]
            fn accepts_first_responder(&self) -> Bool {
                Bool::YES
            }

            #[unsafe(method(wantsUpdateLayer))]
            fn wants_update_layer(&self) -> Bool {
                Bool::YES
            }

            #[unsafe(method(updateLayer))]
            fn update_layer(&self) {
                // Surface presentation directly updates `CALayer.contents` on IOSurface FrameReady;
                // keeping `wantsUpdateLayer == YES` prevents AppKit from clobbering `layer.contents`
                // with a blank backing store during display or live resize.
            }

            #[unsafe(method(isFlipped))]
            fn is_flipped(&self) -> Bool {
                Bool::NO
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    unsafe {
                        let ctx: *mut AnyObject = msg_send![self, inputContext];
                        if !ctx.is_null() {
                            let _: Bool = msg_send![ctx, handleEvent: event];
                        }
                    }
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    let clicks = event.clickCount().max(1) as usize;
                    dispatch_to_orch(wid, RemoteInputEvent::MouseDown {
                        button: RemoteMouseButton::Left,
                        x, y, click_count: clicks, modifiers: mods,
                    });
                }
            }

            #[unsafe(method(mouseUp:))]
            fn mouse_up(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    let clicks = event.clickCount().max(1) as usize;
                    dispatch_to_orch(wid, RemoteInputEvent::MouseUp {
                        button: RemoteMouseButton::Left,
                        x, y, click_count: clicks, modifiers: mods,
                    });
                }
            }

            #[unsafe(method(rightMouseDown:))]
            fn right_mouse_down(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    dispatch_to_orch(wid, RemoteInputEvent::MouseDown {
                        button: RemoteMouseButton::Right,
                        x, y, click_count: event.clickCount().max(1) as usize, modifiers: mods,
                    });
                }
            }

            #[unsafe(method(rightMouseUp:))]
            fn right_mouse_up(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    dispatch_to_orch(wid, RemoteInputEvent::MouseUp {
                        button: RemoteMouseButton::Right,
                        x, y, click_count: event.clickCount().max(1) as usize, modifiers: mods,
                    });
                }
            }

            #[unsafe(method(mouseMoved:))]
            fn mouse_moved(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    dispatch_to_orch(wid, RemoteInputEvent::MouseMove {
                        x, y, pressed_button: None, modifiers: mods,
                    });
                }
            }

            #[unsafe(method(mouseDragged:))]
            fn mouse_dragged(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    dispatch_to_orch(wid, RemoteInputEvent::MouseMove {
                        x, y, pressed_button: Some(RemoteMouseButton::Left), modifiers: mods,
                    });
                }
            }

            #[unsafe(method(scrollWheel:))]
            fn scroll_wheel(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    let precise = event.hasPreciseScrollingDeltas();
                    dispatch_to_orch(wid, RemoteInputEvent::ScrollWheel {
                        x,
                        y,
                        delta_x: event.scrollingDeltaX() as f32,
                        delta_y: event.scrollingDeltaY() as f32,
                        precise,
                        modifiers: mods,
                    });
                }
            }

            #[unsafe(method(rightMouseDragged:))]
            fn right_mouse_dragged(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    dispatch_to_orch(wid, RemoteInputEvent::MouseMove {
                        x, y, pressed_button: Some(RemoteMouseButton::Right), modifiers: mods,
                    });
                }
            }

            #[unsafe(method(otherMouseDown:))]
            fn other_mouse_down(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    let button = match event.buttonNumber() {
                        2 => RemoteMouseButton::Middle,
                        3 => RemoteMouseButton::NavigateBack,
                        4 => RemoteMouseButton::NavigateForward,
                        _ => return,
                    };
                    dispatch_to_orch(wid, RemoteInputEvent::MouseDown {
                        button,
                        x,
                        y,
                        click_count: event.clickCount().max(1) as usize,
                        modifiers: mods,
                    });
                }
            }

            #[unsafe(method(otherMouseUp:))]
            fn other_mouse_up(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (x, y) = event_point_in_view(self, event);
                    let mods = modifiers_from_flags(event.modifierFlags());
                    let button = match event.buttonNumber() {
                        2 => RemoteMouseButton::Middle,
                        3 => RemoteMouseButton::NavigateBack,
                        4 => RemoteMouseButton::NavigateForward,
                        _ => return,
                    };
                    dispatch_to_orch(wid, RemoteInputEvent::MouseUp {
                        button,
                        x,
                        y,
                        click_count: event.clickCount().max(1) as usize,
                        modifiers: mods,
                    });
                }
            }

            #[unsafe(method(performKeyEquivalent:))]
            fn perform_key_equivalent(&self, event: &NSEvent) -> Bool {
                let Some(wid) = view_window_id(self) else {
                    return Bool::NO;
                };
                let (key, key_char, mods) = map_macos_key_event(event);
                if key.is_empty() || (!mods.platform && !mods.control) {
                    return Bool::NO;
                }
                dispatch_to_orch(wid, RemoteInputEvent::KeyDown {
                    key,
                    key_char,
                    is_held: event.isARepeat(),
                    modifiers: mods,
                });
                Bool::YES
            }

            #[unsafe(method(keyDown:))]
            fn key_down(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (key, key_char, mods) = map_macos_key_event(event);
                    let (ime_focused, was_marked) = host_state()
                        .lock()
                        .windows
                        .get(&wid)
                        .map_or((false, false), |w| {
                            (w.ime_anchor.focused, w.ime_anchor.has_marked_text)
                        });
                    let route_ime = (!mods.platform && !mods.control && !mods.alt && ime_focused)
                        || (was_marked && !mods.platform && !mods.control);
                    if route_ime {
                        {
                            let mut st = host_state().lock();
                            st.ime_consumed_current_keydown = false;
                            st.ime_do_command_called = false;
                        }
                        let handled_by_ctx = unsafe {
                            let ctx: *mut AnyObject = msg_send![self, inputContext];
                            if !ctx.is_null() {
                                let r: Bool = msg_send![ctx, handleEvent: event];
                                r.as_bool()
                            } else {
                                let arr = NSArray::from_slice(&[event]);
                                let _: () = msg_send![self, interpretKeyEvents: &*arr];
                                false
                            }
                        };
                        let (consumed, do_cmd, now_marked) = {
                            let st = host_state().lock();
                            let m = st
                                .windows
                                .get(&wid)
                                .is_some_and(|w| w.ime_anchor.has_marked_text);
                            (st.ime_consumed_current_keydown, st.ime_do_command_called, m)
                        };
                        if consumed || now_marked || (was_marked && handled_by_ctx && !do_cmd) {
                            return;
                        }
                    }
                    dispatch_to_orch(wid, RemoteInputEvent::KeyDown {
                        key,
                        key_char,
                        is_held: event.isARepeat(),
                        modifiers: mods,
                    });
                }
            }

            #[unsafe(method(keyUp:))]
            fn key_up(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let (key, _, mods) = map_macos_key_event(event);
                    dispatch_to_orch(wid, RemoteInputEvent::KeyUp { key, modifiers: mods });
                }
            }

            #[unsafe(method(flagsChanged:))]
            fn flags_changed(&self, event: &NSEvent) {
                if let Some(wid) = view_window_id(self) {
                    let ime_active = host_state()
                        .lock()
                        .windows
                        .get(&wid)
                        .is_some_and(|w| w.ime_anchor.focused || w.ime_anchor.has_marked_text);
                    if ime_active {
                        // Forward Shift / CapsLock modifier transitions to macOS `NSTextInputContext`
                        // so Chinese/English toggle shortcuts in Apple Pinyin, Sogou, WeType & Rime work.
                        unsafe {
                            let ctx: *mut AnyObject = msg_send![self, inputContext];
                            if !ctx.is_null() {
                                let _: Bool = msg_send![ctx, handleEvent: event];
                            }
                        }
                    }
                    let flags = event.modifierFlags();
                    dispatch_to_orch(wid, RemoteInputEvent::ModifiersChanged {
                        modifiers: modifiers_from_flags(flags),
                        caps_lock: flags.contains(NSEventModifierFlags::CapsLock),
                    });
                }
            }

            #[unsafe(method(setFrameSize:))]
            fn set_frame_size(&self, new_size: NSSize) {
                unsafe {
                    let _: () = msg_send![super(self), setFrameSize: new_size];
                }
                if let Some(wid) = view_window_id(self) {
                    let scale = self
                        .window()
                        .map(|w| w.backingScaleFactor() as f32)
                        .unwrap_or(2.0);
                    let live = self.inLiveResize();
                    let orch = {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&wid) {
                            rec.descriptor.logical_width = new_size.width as f32;
                            rec.descriptor.logical_height = new_size.height as f32;
                            rec.descriptor.scale_factor = scale;
                        }
                        st.orchestrator.clone()
                    };
                    if let Some(o) = orch {
                        let _ = o.notify_window_resized(
                            wid,
                            new_size.width as f32,
                            new_size.height as f32,
                            scale,
                            live,
                        );
                    }
                }
            }
        }

        // Formal `NSTextInputClient` protocol conformance is REQUIRED by AppKit so `NSView.inputContext`
        // returns a live `NSTextInputContext` and macOS activates Chinese/Japanese/Korean IMEs.
        #[allow(non_snake_case)]
        unsafe impl NSTextInputClient for ShellSurfaceView {
            #[unsafe(method(hasMarkedText))]
            fn hasMarkedText(&self) -> bool {
                if let Some(wid) = view_window_id(self) {
                    host_state()
                        .lock()
                        .windows
                        .get(&wid)
                        .is_some_and(|w| w.ime_anchor.has_marked_text)
                } else {
                    false
                }
            }

            #[unsafe(method(unmarkText))]
            fn unmarkText(&self) {
                if let Some(wid) = view_window_id(self) {
                    {
                        let mut st = host_state().lock();
                        st.ime_consumed_current_keydown = true;
                        if let Some(w) = st.windows.get_mut(&wid) {
                            w.ime_anchor.has_marked_text = false;
                            w.ime_anchor.marked_utf16_len = 0;
                            w.ime_anchor.marked_sel_loc = 0;
                            w.ime_anchor.marked_sel_len = 0;
                        }
                    }
                    dispatch_to_orch(wid, RemoteInputEvent::Ime(RemoteImeEvent::UnmarkText));
                }
            }

            #[unsafe(method(doCommandBySelector:))]
            unsafe fn doCommandBySelector(&self, _selector: objc2::runtime::Sel) {
                // Record that AppKit routed a non-text command (Enter/Backspace/Arrows/Esc) so
                // `keyDown:` falls through cleanly to GPUI without AppKit NSBeep().
                host_state().lock().ime_do_command_called = true;
            }

            #[unsafe(method(insertText:replacementRange:))]
            unsafe fn insertText_replacementRange(&self, text: &AnyObject, _range: NSRange) {
                if let Some(wid) = view_window_id(self) {
                    let s: String = unsafe {
                        if let Some(ns_str) = text.downcast_ref::<NSString>() {
                            ns_str.to_string()
                        } else {
                            let extracted: Retained<NSString> = msg_send![text, string];
                            extracted.to_string()
                        }
                    };
                    {
                        let mut st = host_state().lock();
                        st.ime_consumed_current_keydown = true;
                        if let Some(w) = st.windows.get_mut(&wid) {
                            w.ime_anchor.has_marked_text = false;
                            w.ime_anchor.marked_utf16_len = 0;
                            w.ime_anchor.marked_sel_loc = 0;
                            w.ime_anchor.marked_sel_len = 0;
                        }
                    }
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text: s }),
                    );
                }
            }

            #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
            unsafe fn setMarkedText_selectedRange_replacementRange(
                &self,
                text: &AnyObject,
                selected: NSRange,
                _replacement: NSRange,
            ) {
                if let Some(wid) = view_window_id(self) {
                    let s: String = unsafe {
                        if let Some(ns_str) = text.downcast_ref::<NSString>() {
                            ns_str.to_string()
                        } else {
                            let extracted: Retained<NSString> = msg_send![text, string];
                            extracted.to_string()
                        }
                    };
                    let utf16_len = s.encode_utf16().count();
                    let sel_loc = selected.location.min(utf16_len);
                    let sel_len = selected.length.min(utf16_len.saturating_sub(sel_loc));
                    {
                        let mut st = host_state().lock();
                        st.ime_consumed_current_keydown = true;
                        if let Some(w) = st.windows.get_mut(&wid) {
                            w.ime_anchor.has_marked_text = utf16_len > 0;
                            w.ime_anchor.marked_utf16_len = utf16_len;
                            w.ime_anchor.marked_sel_loc = sel_loc;
                            w.ime_anchor.marked_sel_len = sel_len;
                        }
                    }
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::Ime(RemoteImeEvent::SetMarkedText {
                            text: s,
                            selected_start: sel_loc,
                            selected_end: sel_loc.saturating_add(sel_len),
                        }),
                    );
                }
            }

            #[unsafe(method(selectedRange))]
            fn selectedRange(&self) -> NSRange {
                let Some(wid) = view_window_id(self) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                let st = host_state().lock();
                let Some(w) = st.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if w.ime_anchor.has_marked_text {
                    NSRange::new(w.ime_anchor.marked_sel_loc, w.ime_anchor.marked_sel_len)
                } else if w.ime_anchor.focused {
                    NSRange::new(0, 0)
                } else {
                    NSRange::new(NSNotFound as usize, 0)
                }
            }

            #[unsafe(method(markedRange))]
            fn markedRange(&self) -> NSRange {
                let Some(wid) = view_window_id(self) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                let st = host_state().lock();
                let Some(w) = st.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if w.ime_anchor.has_marked_text && w.ime_anchor.marked_utf16_len > 0 {
                    NSRange::new(0, w.ime_anchor.marked_utf16_len)
                } else {
                    NSRange::new(NSNotFound as usize, 0)
                }
            }

            #[unsafe(method_id(validAttributesForMarkedText))]
            fn validAttributesForMarkedText(&self) -> Retained<NSArray<NSAttributedStringKey>> {
                NSArray::new()
            }

            #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
            unsafe fn attributedSubstringForProposedRange_actualRange(
                &self,
                _range: NSRange,
                _actual: NSRangePointer,
            ) -> Option<Retained<NSAttributedString>> {
                None
            }

            #[unsafe(method(characterIndexForPoint:))]
            fn characterIndexForPoint(&self, _point: NSPoint) -> NSUInteger {
                0
            }

            #[unsafe(method(firstRectForCharacterRange:actualRange:))]
            unsafe fn firstRectForCharacterRange_actualRange(
                &self,
                _range: NSRange,
                _actual: NSRangePointer,
            ) -> NSRect {
                let Some(wid) = view_window_id(self) else {
                    return NSRect::ZERO;
                };
                let anchor = host_state()
                    .lock()
                    .windows
                    .get(&wid)
                    .map(|w| w.ime_anchor.clone())
                    .unwrap_or_default();
                let h = self.bounds().size.height;
                let y_bl = (h - (anchor.caret_y as f64 + anchor.caret_h as f64)).max(0.0);
                let local = NSRect::new(
                    NSPoint::new(anchor.caret_x as f64, y_bl),
                    NSSize::new(anchor.caret_w.max(2.0) as f64, anchor.caret_h.max(16.0) as f64),
                );
                let in_win = self.convertRect_toView(local, None);
                if let Some(win) = self.window() {
                    win.convertRectToScreen(in_win)
                } else {
                    in_win
                }
            }
        }
    );

    fn notification_window(note: &NSNotification) -> Option<(u64, usize)> {
        let obj = note.object()?;
        let ptr = (&*obj as *const AnyObject) as usize;
        let wid = host_state().lock().win_to_wid.get(&ptr).copied()?;
        Some((wid, ptr))
    }

    /// Tear down any temporary fullscreen relay cover window and cancel its failsafe timer.
    /// Must run on the macOS main thread.
    fn dismiss_fullscreen_cover_on_main() {
        let (cover_ptr, timer_ptr) = {
            let mut st = host_state().lock();
            st.fast_enter_fullscreen_for_shell_upgrade = false;
            (
                std::mem::replace(&mut st.cover_win_ptr, 0),
                std::mem::replace(&mut st.cover_timer_ptr, 0),
            )
        };
        unsafe {
            if timer_ptr != 0 {
                let timer = Retained::from_raw(timer_ptr as *mut NSTimer);
                if let Some(t) = timer {
                    t.invalidate();
                }
            }
            if cover_ptr != 0 {
                let win = Retained::from_raw(cover_ptr as *mut NSWindow);
                if let Some(w) = win {
                    if let Some(cat) = AnyClass::get(c"CATransaction") {
                        let _: () = msg_send![cat, begin];
                        let _: () = msg_send![cat, setDisableActions: Bool::YES];
                    }
                    w.orderOut(None);
                    w.close();
                    if let Some(cat) = AnyClass::get(c"CATransaction") {
                        let _: () = msg_send![cat, commit];
                        let _: () = msg_send![cat, flush];
                    }
                }
            }
        }
    }

    /// Synchronously apply a rendered `SharedPixelSurface` (`IOSurface`) to a view's `CALayer`.
    unsafe fn apply_surface_to_view_layer_on_main(
        view_ptr: usize,
        surface: &SharedPixelSurface,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        flush_transaction: bool,
    ) {
        if view_ptr == 0 {
            return;
        }
        let Some(io_ptr) = surface.iosurface_raw_ptr() else {
            return;
        };
        let view = &*(view_ptr as *const NSView);
        let layer: *mut AnyObject = msg_send![view, layer];
        if layer.is_null() {
            return;
        }
        let bw = surface.width() as f64;
        let bh = surface.height() as f64;
        let vw = (logical_width as f64 * scale_factor as f64).min(bw);
        let vh = (logical_height as f64 * scale_factor as f64).min(bh);
        if let Some(cat) = AnyClass::get(c"CATransaction") {
            let _: () = msg_send![cat, begin];
            let _: () = msg_send![cat, setDisableActions: Bool::YES];
        }
        let _: () = msg_send![layer, setContentsScale: scale_factor as f64];
        let cw = (vw / bw.max(1.0)).clamp(0.01, 1.0);
        let ch = (vh / bh.max(1.0)).clamp(0.01, 1.0);
        let crop = NSRect::new(
            NSPoint::new(0.0, (1.0 - ch).clamp(0.0, 1.0)),
            NSSize::new(cw, ch),
        );
        let _: () = msg_send![layer, setContentsRect: crop];
        let _: () = msg_send![layer, setContents: io_ptr as *const AnyObject];
        if let Some(cat) = AnyClass::get(c"CATransaction") {
            let _: () = msg_send![cat, commit];
            if flush_transaction {
                let _: () = msg_send![cat, flush];
            }
        }
    }

    define_class!(
        /// `NSApplicationDelegate` receiving reactive background/foreground transitions and
        /// Dock-reopen events so silent background Shell restarts trigger promptly and deferred
        /// fullscreen windows reveal smoothly when the user returns.
        #[unsafe(super(NSObject))]
        #[name = "SnailDockShellAppDelegate"]
        struct ShellAppDelegate;

        impl ShellAppDelegate {
            #[unsafe(method(applicationDidResignActive:))]
            fn application_did_resign_active(&self, _note: &NSNotification) {
                let orch = host_state().lock().orchestrator.clone();
                if let Some(o) = orch {
                    o.on_app_resigned_active();
                }
            }

            #[unsafe(method(applicationDidBecomeActive:))]
            fn application_did_become_active(&self, _note: &NSNotification) {
                if let Some(mtm) = MainThreadMarker::new() {
                    MacOsShellPresenter::reveal_deferred_fullscreen_windows_on_main(mtm);
                }
                let orch = host_state().lock().orchestrator.clone();
                if let Some(o) = orch {
                    o.on_app_became_active();
                }
            }

            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn application_should_handle_reopen(
                &self,
                _app: &NSApplication,
                has_visible_windows: Bool,
            ) -> Bool {
                if !has_visible_windows.as_bool() {
                    if let Some(mtm) = MainThreadMarker::new() {
                        MacOsShellPresenter::reveal_deferred_fullscreen_windows_on_main(mtm);
                    }
                }
                Bool::YES
            }
        }
    );

    define_class!(
        /// `NSWindowDelegate` + VSync timer target for Tier 1 Immortal Windows.
        ///
        /// Keeps `RemoteWindowDescriptor` synchronized across moves, resizes, focus, native
        /// fullscreen transitions (auto-draining deferred `shell_required` upgrades on fullscreen
        /// exit), and provides a short custom fullscreen-exit animation for rare shell upgrades.
        #[unsafe(super(NSObject))]
        #[name = "SnailDockShellWindowDelegate"]
        struct ShellWindowDelegate;

        impl ShellWindowDelegate {
            #[unsafe(method(windowWillEnterFullScreen:))]
            fn window_will_enter_fullscreen(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let frame = unsafe { (&*(wptr as *const NSWindow)).frame() };
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        if !rec.descriptor.is_fullscreen && !rec.descriptor.is_borderless_fullscreen
                        {
                            rec.pre_fullscreen_frame = Some(frame);
                        }
                    }
                }
            }

            #[unsafe(method(windowDidEnterFullScreen:))]
            fn window_did_enter_fullscreen(&self, note: &NSNotification) {
                dismiss_fullscreen_cover_on_main();
                if let Some((wid, _)) = notification_window(note) {
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        rec.descriptor.is_fullscreen = true;
                        rec.descriptor.is_borderless_fullscreen = false;
                        rec.pending_deferred_fullscreen = false;
                    }
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::FullscreenChanged {
                            fullscreen: true,
                            borderless: false,
                        },
                    );
                }
            }

            #[unsafe(method(windowDidFailToEnterFullScreen:))]
            fn window_did_fail_to_enter_fullscreen(&self, _window: &NSWindow) {
                dismiss_fullscreen_cover_on_main();
            }

            #[unsafe(method(windowDidExitFullScreen:))]
            fn window_did_exit_fullscreen(&self, note: &NSNotification) {
                if let Some((wid, _)) = notification_window(note) {
                    let orch = {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&wid) {
                            rec.descriptor.is_fullscreen = false;
                            rec.descriptor.is_borderless_fullscreen = false;
                        }
                        st.fast_exit_fullscreen_for_shell_upgrade = false;
                        st.orchestrator.clone()
                    };
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::FullscreenChanged {
                            fullscreen: false,
                            borderless: false,
                        },
                    );
                    if let Some(o) = orch {
                        o.on_exited_native_fullscreen();
                    }
                }
            }

            #[unsafe(method(windowDidMove:))]
            fn window_did_move(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let win = unsafe { &*(wptr as *const NSWindow) };
                    let frame = win.frame();
                    let scr = win.screen();
                    let live_uuid = scr.as_deref().and_then(nsscreen_uuid);
                    let live_disp_id = scr
                        .as_deref()
                        .zip(MainThreadMarker::new())
                        .and_then(|(s, mtm)| display_index_for_screen(mtm, s))
                        .map(|idx| idx as u32 + 1);
                    let display_id = {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&wid) {
                            rec.descriptor.x = frame.origin.x as f32;
                            rec.descriptor.y = frame.origin.y as f32;
                            if let Some(id) = live_disp_id {
                                rec.descriptor.display_id = id;
                            }
                            if let Some(u) = live_uuid {
                                rec.last_display_uuid = Some(u);
                            }
                            if !rec.descriptor.is_fullscreen
                                && !rec.descriptor.is_borderless_fullscreen
                            {
                                rec.pre_fullscreen_frame = Some(frame);
                            }
                            rec.descriptor.display_id
                        } else {
                            1
                        }
                    };
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::WindowMoved {
                            x: frame.origin.x as f32,
                            y: frame.origin.y as f32,
                            display_id,
                        },
                    );
                }
            }

            #[unsafe(method(windowDidChangeScreen:))]
            fn window_did_change_screen(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let win = unsafe { &*(wptr as *const NSWindow) };
                    let frame = win.frame();
                    let scr = win.screen();
                    let live_uuid = scr.as_deref().and_then(nsscreen_uuid);
                    let live_disp_id = scr
                        .as_deref()
                        .zip(MainThreadMarker::new())
                        .and_then(|(s, mtm)| display_index_for_screen(mtm, s))
                        .map(|idx| idx as u32 + 1);
                    let display_id = {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&wid) {
                            if let Some(id) = live_disp_id {
                                rec.descriptor.display_id = id;
                            }
                            if let Some(u) = live_uuid {
                                rec.last_display_uuid = Some(u);
                            }
                            if !rec.descriptor.is_fullscreen
                                && !rec.descriptor.is_borderless_fullscreen
                            {
                                rec.pre_fullscreen_frame = Some(frame);
                            }
                            rec.descriptor.display_id
                        } else {
                            1
                        }
                    };
                    dispatch_to_orch(
                        wid,
                        RemoteInputEvent::WindowMoved {
                            x: frame.origin.x as f32,
                            y: frame.origin.y as f32,
                            display_id,
                        },
                    );
                }
            }

            #[unsafe(method(windowDidResize:))]
            fn window_did_resize(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let frame = unsafe { (&*(wptr as *const NSWindow)).frame() };
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        if !rec.descriptor.is_fullscreen && !rec.descriptor.is_borderless_fullscreen
                        {
                            rec.pre_fullscreen_frame = Some(frame);
                        }
                    }
                }
            }

            #[unsafe(method(windowDidBecomeKey:))]
            fn window_did_become_key(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let (vptr, should_restore_fs, target_fs_frame) = {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&wid) {
                            rec.descriptor.is_active = true;
                            let restore_fs =
                                rec.pending_deferred_fullscreen && !rec.descriptor.is_fullscreen;
                            let target_frame = if restore_fs {
                                rec.pending_deferred_fullscreen = false;
                                rec.deferred_fullscreen_target_frame.take()
                            } else {
                                None
                            };
                            (rec.surface_view_ptr, restore_fs, target_frame)
                        } else {
                            (0, false, None)
                        }
                    };
                    if wptr != 0 && vptr != 0 {
                        unsafe {
                            let win = &*(wptr as *const NSWindow);
                            let view = &*(vptr as *const ShellSurfaceView);
                            let fr_ptr: *const AnyObject = msg_send![win, firstResponder];
                            let win_obj = wptr as *const AnyObject;
                            if fr_ptr.is_null() || fr_ptr == win_obj {
                                let _ = win.makeFirstResponder(Some(view));
                            }
                            let cur_fr: *const AnyObject = msg_send![win, firstResponder];
                            if cur_fr == (vptr as *const AnyObject) {
                                let ctx: *mut AnyObject = msg_send![view, inputContext];
                                if !ctx.is_null() {
                                    let _: () = msg_send![ctx, activate];
                                }
                            }
                        }
                    }
                    dispatch_to_orch(wid, RemoteInputEvent::FocusChanged { active: true });
                    if should_restore_fs && wptr != 0 {
                        run_on_main_async(move || unsafe {
                            let still_valid = host_state()
                                .lock()
                                .windows
                                .values()
                                .any(|r| r.nswindow_ptr == wptr);
                            if still_valid {
                                let win = &*(wptr as *const NSWindow);
                                if !win.styleMask().contains(Mask::FullScreen) {
                                    if let Some(tf) = target_fs_frame {
                                        if !rects_meaningfully_intersect(win.frame(), tf) {
                                            win.setFrame_display(tf, false);
                                        }
                                    }
                                    win.toggleFullScreen(None);
                                }
                            }
                        });
                    }
                }
            }

            #[unsafe(method(windowDidResignKey:))]
            fn window_did_resign_key(&self, note: &NSNotification) {
                if let Some((wid, _)) = notification_window(note) {
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        rec.descriptor.is_active = false;
                    }
                    dispatch_to_orch(wid, RemoteInputEvent::FocusChanged { active: false });
                }
            }

            #[unsafe(method(windowDidMiniaturize:))]
            fn window_did_miniaturize(&self, note: &NSNotification) {
                if let Some((wid, _)) = notification_window(note) {
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        rec.descriptor.is_minimized = true;
                    }
                }
            }

            #[unsafe(method(windowDidDeminiaturize:))]
            fn window_did_deminiaturize(&self, note: &NSNotification) {
                if let Some((wid, _)) = notification_window(note) {
                    if let Some(rec) = host_state().lock().windows.get_mut(&wid) {
                        rec.descriptor.is_minimized = false;
                    }
                }
            }

            #[unsafe(method(windowWillClose:))]
            fn window_will_close(&self, note: &NSNotification) {
                if let Some((wid, wptr)) = notification_window(note) {
                    let (remaining, orch) = {
                        let mut st = host_state().lock();
                        if let Some(r) = st.windows.remove(&wid) {
                            st.view_to_wid.remove(&r.surface_view_ptr);
                        }
                        st.win_to_wid.remove(&wptr);
                        (st.windows.len(), st.orchestrator.clone())
                    };
                    snaildock_platform::release_macos_window_uid_tracking(wid);
                    if remaining == 0 {
                        if let Some(o) = orch {
                            o.shutdown_all();
                        }
                        if let Some(mtm) = MainThreadMarker::new() {
                            NSApplication::sharedApplication(mtm).terminate(None);
                        }
                    } else if let Some(o) = orch {
                        o.dispatch_input(wid, RemoteInputEvent::CloseRequested);
                    }
                }
            }

            #[unsafe(method(customWindowsToEnterFullScreenForWindow:))]
            fn custom_windows_to_enter_fullscreen(
                &self,
                window: &NSWindow,
            ) -> *mut NSArray<NSWindow> {
                if !host_state().lock().fast_enter_fullscreen_for_shell_upgrade {
                    return std::ptr::null_mut();
                }
                let arr = NSArray::from_slice(&[window]);
                Retained::autorelease_return(arr)
            }

            #[unsafe(method(window:startCustomAnimationToEnterFullScreenWithDuration:))]
            fn start_custom_enter_fullscreen_animation(&self, window: &NSWindow, _duration: f64) {
                if let Some(scr) = window.screen() {
                    let target = scr.frame();
                    window.setFrame_display_animate(target, true, false);
                }
            }

            #[unsafe(method(onCoverFailsafeTick:))]
            fn on_cover_failsafe_tick(&self, _timer: &NSTimer) {
                dismiss_fullscreen_cover_on_main();
            }

            #[unsafe(method(customWindowsToExitFullScreenForWindow:))]
            fn custom_windows_to_exit_fullscreen(
                &self,
                window: &NSWindow,
            ) -> *mut NSArray<NSWindow> {
                if !host_state().lock().fast_exit_fullscreen_for_shell_upgrade {
                    return std::ptr::null_mut();
                }
                let arr = NSArray::from_slice(&[window]);
                Retained::autorelease_return(arr)
            }

            #[unsafe(method(window:startCustomAnimationToExitFullScreenWithDuration:))]
            fn start_custom_exit_fullscreen_animation(&self, window: &NSWindow, _duration: f64) {
                if let Some(scr) = window.screen() {
                    let target = scr.visibleFrame();
                    window.setFrame_display_animate(target, true, false);
                }
            }

            #[unsafe(method(onVsyncTick:))]
            fn on_vsync_tick(&self, _timer: &NSTimer) {
                let (orch, wids) = {
                    let st = host_state().lock();
                    (
                        st.orchestrator.clone(),
                        st.windows.keys().copied().collect::<Vec<_>>(),
                    )
                };
                if let Some(o) = orch {
                    let now_ns = snaildock_sys::monotonic_ms().saturating_mul(1_000_000);
                    for wid in wids {
                        o.notify_vsync(wid, now_ns);
                    }
                }
            }
        }
    );

    define_class!(
        /// Long-lived AppKit target receiving clicks from Tier 2's mirrored `NSMenu` items.
        #[unsafe(super(NSObject))]
        #[name = "SnailDockShellMenuTarget"]
        struct ShellMenuTarget;

        impl ShellMenuTarget {
            #[unsafe(method(handleRemoteMenuItem:))]
            fn handle_remote_menu_item(&self, sender: &NSMenuItem) {
                let tag = sender.tag();
                if tag >= 0 {
                    let orch = host_state().lock().orchestrator.clone();
                    if let Some(o) = orch {
                        o.dispatch_menu_action(tag as u32);
                    }
                }
            }

            #[unsafe(method(validateMenuItem:))]
            fn validate_menu_item(&self, _item: &NSMenuItem) -> Bool {
                Bool::YES
            }
        }
    );

    fn ensure_menu_target() -> usize {
        let mut st = host_state().lock();
        if st.menu_target_ptr == 0 {
            let target: Retained<ShellMenuTarget> = unsafe {
                let alloc = ShellMenuTarget::alloc();
                msg_send![alloc, init]
            };
            st.menu_target_ptr = Retained::into_raw(target) as usize;
        }
        st.menu_target_ptr
    }

    fn modifier_mask_from_remote(m: &RemoteModifiers) -> NSEventModifierFlags {
        let mut mask = NSEventModifierFlags::empty();
        if m.platform {
            mask |= NSEventModifierFlags::Command;
        }
        if m.control {
            mask |= NSEventModifierFlags::Control;
        }
        if m.alt {
            mask |= NSEventModifierFlags::Option;
        }
        if m.shift {
            mask |= NSEventModifierFlags::Shift;
        }
        mask
    }

    fn build_nsmenu(mtm: MainThreadMarker, menu: &RemoteMenu, target_ptr: usize) -> Retained<NSMenu> {
        let ns_menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &ns(&menu.name));
        for entry in &menu.items {
            let item = match entry {
                RemoteMenuItem::Separator => NSMenuItem::separatorItem(mtm),
                RemoteMenuItem::Action {
                    name,
                    action_id,
                    key_equivalent,
                    modifiers,
                } => {
                    let ke = key_equivalent.as_deref().unwrap_or("");
                    let it = unsafe {
                        NSMenuItem::initWithTitle_action_keyEquivalent(
                            mtm.alloc::<NSMenuItem>(),
                            &ns(name),
                            Some(sel!(handleRemoteMenuItem:)),
                            &ns(ke),
                        )
                    };
                    unsafe {
                        let _: () = msg_send![&*it, setTarget: target_ptr as *const AnyObject];
                    }
                    it.setTag(*action_id as isize);
                    if !ke.is_empty() {
                        it.setKeyEquivalentModifierMask(modifier_mask_from_remote(modifiers));
                        unsafe {
                            if msg_send![&*it, respondsToSelector: sel!(setAllowsAutomaticKeyEquivalentLocalization:)] {
                                let _: () = msg_send![&*it, setAllowsAutomaticKeyEquivalentLocalization: Bool::NO];
                            }
                        }
                    }
                    it
                }
                RemoteMenuItem::Submenu(sub) => {
                    let it = NSMenuItem::new(mtm);
                    it.setTitle(&ns(&sub.name));
                    let sub_menu = build_nsmenu(mtm, sub, target_ptr);
                    it.setSubmenu(Some(&sub_menu));
                    it
                }
            };
            ns_menu.addItem(&item);
        }
        ns_menu
    }

    /// Hardware-composited AppKit presenter implementing [`ShellPresenter`].
    pub struct MacOsShellPresenter;

    impl MacOsShellPresenter {
        pub fn attach_orchestrator(orch: ShellOrchestrator) {
            host_state().lock().orchestrator = Some(orch);
        }

        /// Bootstrap the `NSApplication` and create the primary immortal `NSWindow` on the main thread.
        #[allow(clippy::too_many_arguments)]
        pub fn bootstrap_primary_window(
            mtm: MainThreadMarker,
            title: &str,
            width: f32,
            height: f32,
            fullscreen: bool,
            borderless_fullscreen: bool,
            saved_frame: Option<[f64; 4]>,
            target_display_uuid: Option<&str>,
            silent: bool,
            defer_fullscreen_until_active: bool,
        ) -> Result<RemoteWindowDescriptor> {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            Self::install_app_delegate(&app);
            Self::install_minimal_app_menu(mtm, &app);
            Self::create_window_on_main(
                mtm,
                "main",
                title,
                width,
                height,
                fullscreen,
                borderless_fullscreen,
                saved_frame,
                target_display_uuid,
                silent,
                defer_fullscreen_until_active,
            )
        }

        fn install_app_delegate(app: &NSApplication) {
            let mut st = host_state().lock();
            if st.app_delegate_ptr != 0 {
                return;
            }
            let delegate: Retained<ShellAppDelegate> = unsafe {
                let alloc = ShellAppDelegate::alloc();
                msg_send![alloc, init]
            };
            unsafe {
                let _: () = msg_send![app, setDelegate: &*delegate];
            }
            st.app_delegate_ptr = Retained::into_raw(delegate) as usize;
        }

        /// Bootstrap the replacement Shell in `Accessory` activation policy (no duplicate Dock
        /// icon) and create its windows hidden / alpha=0 at exact saved geometry (or fullscreen
        /// screen bounds for `HandoffRelayMode::Fullscreen`) so the Worker can warm up and paint
        /// its first frame before visual cutover.
        #[allow(clippy::too_many_arguments)]
        pub fn bootstrap_for_relay(
            mtm: MainThreadMarker,
            title: &str,
            init_w: f32,
            init_h: f32,
            saved_frame: Option<[f64; 4]>,
            target_display_uuid: Option<&str>,
            was_borderless: bool,
            mode: HandoffRelayMode,
        ) -> Result<RemoteWindowDescriptor> {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            Self::install_app_delegate(&app);
            Self::install_minimal_app_menu(mtm, &app);

            let screens = NSScreen::screens(mtm);
            let matched_screen = target_display_uuid
                .filter(|s| !s.trim().is_empty())
                .and_then(|want| {
                    for i in 0..screens.count() {
                        let scr = screens.objectAtIndex(i);
                        if nsscreen_uuid(&scr).is_some_and(|u| u.eq_ignore_ascii_case(want)) {
                            return Some(scr);
                        }
                    }
                    None
                })
                .or_else(|| NSScreen::mainScreen(mtm))
                .or_else(|| (screens.count() > 0).then(|| screens.objectAtIndex(0)));

            // For foreground fullscreen relay, size the hidden window to exact `screen.frame()` so
            // the Worker immediately renders its first frame at fullscreen dimensions!
            let (win_frame_opt, win_w, win_h, pre_fs_saved_rect) =
                if mode == HandoffRelayMode::Fullscreen {
                    let sf = matched_screen.as_ref().map(|s| s.frame());
                    let pre_rect = saved_frame.and_then(|[x, y, w, h]| {
                        (w >= 480.0 && h >= 360.0)
                            .then_some(NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)))
                    });
                    if let Some(f) = sf {
                        (
                            Some([f.origin.x, f.origin.y, f.size.width, f.size.height]),
                            f.size.width as f32,
                            f.size.height as f32,
                            pre_rect,
                        )
                    } else {
                        (saved_frame, init_w, init_h, pre_rect)
                    }
                } else {
                    (saved_frame, init_w, init_h, None)
                };

            let defer_fs = mode == HandoffRelayMode::SilentBackgroundFullscreen;
            let desc = Self::create_window_on_main(
                mtm,
                "main",
                title,
                win_w,
                win_h,
                false,
                was_borderless,
                win_frame_opt,
                target_display_uuid,
                true,
                defer_fs,
            )?;

            // Put the freshly created window into relay staging state (no AppKit animation,
            // invisible until post-handoff IOSurface frame is flushed to CALayer).
            let (wptr, target_rect) = {
                let mut st = host_state().lock();
                if let Some(rec) = st.windows.get_mut(&desc.window_id) {
                    if let Some(pre) = pre_fs_saved_rect {
                        rec.pre_fullscreen_frame = Some(pre);
                    }
                    let tr = win_frame_opt.map(|[x, y, w, h]| {
                        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
                    });
                    (rec.nswindow_ptr, tr)
                } else {
                    (0, None)
                }
            };
            if wptr != 0 {
                unsafe {
                    let win = &*(wptr as *const NSWindow);
                    let _: () = msg_send![win, setAnimationBehavior: 2isize];
                    match mode {
                        HandoffRelayMode::Windowed => {
                            let _: () = msg_send![win, setAlphaValue: 0.0f64];
                            if let Some(tr) = target_rect {
                                win.setFrame_display(tr, false);
                            }
                            let _: () = msg_send![win, orderFrontRegardless];
                        }
                        HandoffRelayMode::SilentBackground => {
                            let _: () = msg_send![win, setAlphaValue: 0.0f64];
                            if let Some(tr) = target_rect {
                                win.setFrame_display(tr, false);
                            }
                            win.orderBack(None);
                        }
                        HandoffRelayMode::Fullscreen => {
                            let _: () = msg_send![win, setAlphaValue: 0.0f64];
                            if let Some(tr) = target_rect {
                                win.setFrame_display(tr, false);
                            }
                            win.orderOut(None);
                        }
                        HandoffRelayMode::SilentBackgroundFullscreen => {
                            // Keep completely ordered out off-screen so it never peeks behind
                            // user's Desktop apps; revealed smoothly when user returns!
                            let _: () = msg_send![win, setAlphaValue: 1.0f64];
                            win.orderOut(None);
                        }
                    }
                }
            }
            Ok(desc)
        }

        /// Synchronously flush every hosted window's latest rendered `IOSurface` onto its
        /// `CALayer` and flush CoreAnimation before `app.run()` starts.
        pub fn flush_presented_surfaces_on_main(_mtm: MainThreadMarker) {
            let items: Vec<(usize, Arc<SharedPixelSurface>, f32, f32, f32)> = {
                let st = host_state().lock();
                st.windows
                    .values()
                    .filter_map(|rec| {
                        let surf = rec.presented_surface.as_ref()?.clone();
                        let (lw, lh) = if rec.presented_logical_size.0 > 0.0
                            && rec.presented_logical_size.1 > 0.0
                        {
                            rec.presented_logical_size
                        } else {
                            (rec.descriptor.logical_width, rec.descriptor.logical_height)
                        };
                        let sc = if rec.presented_scale > 0.0 {
                            rec.presented_scale
                        } else {
                            rec.descriptor.scale_factor
                        };
                        Some((rec.surface_view_ptr, surf, lw, lh, sc))
                    })
                    .collect()
            };
            for (vptr, surf, lw, lh, sc) in items {
                unsafe {
                    apply_surface_to_view_layer_on_main(vptr, &surf, lw, lh, sc, true);
                }
            }
        }

        /// Reveal staged windowed relay windows instantaneously (`alphaValue = 1.0`, zero AppKit
        /// fade animation, flushed synchronously to WindowServer) directly over the exiting Shell.
        pub fn reveal_relay_windowed_on_main(_mtm: MainThreadMarker, background: bool) {
            let wptrs: Vec<usize> = host_state()
                .lock()
                .windows
                .values()
                .map(|r| r.nswindow_ptr)
                .filter(|&p| p != 0)
                .collect();
            unsafe {
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, begin];
                    let _: () = msg_send![cat, setDisableActions: Bool::YES];
                }
                for wptr in wptrs {
                    let win = &*(wptr as *const NSWindow);
                    let _: () = msg_send![win, setAlphaValue: 1.0f64];
                    if background {
                        win.orderBack(None);
                    } else {
                        let _: () = msg_send![win, orderFrontRegardless];
                    }
                }
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, commit];
                    let _: () = msg_send![cat, flush];
                }
            }
        }

        /// Display an opaque borderless `CanJoinAllSpaces | FullScreenAuxiliary` cover window
        /// holding the freshly rendered post-handoff `IOSurface` frame over the target display so
        /// Old Shell can exit Space A with zero Desktop flash while New Shell enters fullscreen.
        pub fn show_fullscreen_relay_cover_on_main(mtm: MainThreadMarker) {
            let primary_snapshot = {
                let st = host_state().lock();
                st.windows
                    .values()
                    .find(|r| r.descriptor.kind == "main")
                    .or_else(|| st.windows.values().next())
                    .and_then(|rec| {
                        let surf = rec.presented_surface.as_ref()?.clone();
                        let (lw, lh) = if rec.presented_logical_size.0 > 0.0
                            && rec.presented_logical_size.1 > 0.0
                        {
                            rec.presented_logical_size
                        } else {
                            (rec.descriptor.logical_width, rec.descriptor.logical_height)
                        };
                        let sc = if rec.presented_scale > 0.0 {
                            rec.presented_scale
                        } else {
                            rec.descriptor.scale_factor
                        };
                        Some((rec.nswindow_ptr, surf, lw, lh, sc, rec.last_display_uuid.clone()))
                    })
            };
            let Some((wptr, surf, lw, lh, sc, disp_uuid)) = primary_snapshot else {
                return;
            };
            let screens = NSScreen::screens(mtm);
            let screen = disp_uuid
                .as_deref()
                .and_then(|want| {
                    for i in 0..screens.count() {
                        let s = screens.objectAtIndex(i);
                        if nsscreen_uuid(&s).is_some_and(|u| u.eq_ignore_ascii_case(want)) {
                            return Some(s);
                        }
                    }
                    None
                })
                .or_else(|| {
                    (wptr != 0)
                        .then(|| unsafe { (&*(wptr as *const NSWindow)).screen() })
                        .flatten()
                })
                .or_else(|| NSScreen::mainScreen(mtm))
                .or_else(|| (screens.count() > 0).then(|| screens.objectAtIndex(0)));
            let Some(scr) = screen else {
                return;
            };
            let frame = scr.frame();
            let cover = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc::<NSWindow>(),
                    frame,
                    Mask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            cover.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.07, 0.08, 0.11, 1.0,
            )));
            cover.setCollectionBehavior(
                Coll::CanJoinAllSpaces
                    | Coll::FullScreenAuxiliary
                    | Coll::Stationary
                    | Coll::Transient
                    | Coll::IgnoresCycle,
            );
            unsafe {
                let _: () = msg_send![&*cover, setLevel: 25isize];
                let _: () = msg_send![&*cover, setAnimationBehavior: 2isize];
                let _: () = msg_send![&*cover, setIgnoresMouseEvents: Bool::YES];
                let _: () = msg_send![&*cover, setOpaque: Bool::YES];
            }
            let view_rect = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
            let view: Retained<NSView> = unsafe {
                let alloc = mtm.alloc::<NSView>();
                msg_send![alloc, initWithFrame: view_rect]
            };
            unsafe {
                if let Some(ca_layer_cls) = AnyClass::get(c"CALayer") {
                    let layer: *mut AnyObject = msg_send![ca_layer_cls, layer];
                    if !layer.is_null() {
                        let _: () = msg_send![layer, setOpaque: Bool::YES];
                        let _: () = msg_send![layer, setContentsGravity: &*ns("resize")];
                        let _: () = msg_send![&*view, setLayer: layer];
                    }
                }
            }
            view.setWantsLayer(true);
            cover.setContentView(Some(&view));
            let vptr = (&*view as *const NSView) as usize;
            unsafe {
                apply_surface_to_view_layer_on_main(vptr, &surf, lw, lh, sc, false);
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, begin];
                    let _: () = msg_send![cat, setDisableActions: Bool::YES];
                }
                cover.setFrame_display(frame, true);
                let _: () = msg_send![&*cover, orderFrontRegardless];
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, commit];
                    let _: () = msg_send![cat, flush];
                }
            }
            // Arm a 1.2s failsafe timer so the cover window can NEVER remain stuck on screen even
            // if macOS Mission Control declines or cancels the fullscreen transition.
            let target: Retained<ShellWindowDelegate> = unsafe {
                let alloc = ShellWindowDelegate::alloc();
                msg_send![alloc, init]
            };
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    1.2,
                    &target,
                    sel!(onCoverFailsafeTick:),
                    None,
                    false,
                )
            };
            let _ = Retained::into_raw(target);
            dismiss_fullscreen_cover_on_main();
            let mut st = host_state().lock();
            st.cover_win_ptr = Retained::into_raw(cover) as usize;
            st.cover_timer_ptr = Retained::into_raw(timer) as usize;
        }

        /// After Old Shell exits behind the cover window, promote New Shell to `Regular`, activate,
        /// reveal `main_win`, and enter native fullscreen in 1 fast transition.
        pub fn enter_fullscreen_after_relay_on_main(mtm: MainThreadMarker) {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);

            let main_win_info = {
                let mut st = host_state().lock();
                st.fast_enter_fullscreen_for_shell_upgrade = true;
                st.windows
                    .values()
                    .find(|r| r.descriptor.kind == "main")
                    .or_else(|| st.windows.values().next())
                    .map(|r| (r.nswindow_ptr, r.surface_view_ptr))
            };
            if let Some((wptr, vptr)) = main_win_info {
                if wptr != 0 {
                    unsafe {
                        let win = &*(wptr as *const NSWindow);
                        let _: () = msg_send![win, setAlphaValue: 1.0f64];
                        win.makeKeyAndOrderFront(None);
                        if vptr != 0 {
                            let view = &*(vptr as *const ShellSurfaceView);
                            let _ = win.makeFirstResponder(Some(view));
                        }
                        if !win.styleMask().contains(Mask::FullScreen) {
                            win.toggleFullScreen(None);
                        } else {
                            dismiss_fullscreen_cover_on_main();
                        }
                    }
                }
            }
        }

        /// Promote a windowed or silent-background relay Shell from `Accessory` to `Regular`
        /// once Old Shell has exited. Only activates & focuses when `activate == true`.
        pub fn promote_relay_app_to_regular(
            mtm: MainThreadMarker,
            activate: bool,
            focused_window_id: Option<u64>,
        ) {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            if !activate {
                return;
            }
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            let target = {
                let st = host_state().lock();
                focused_window_id
                    .and_then(|wid| st.windows.get(&wid))
                    .or_else(|| st.windows.values().find(|r| r.descriptor.kind == "main"))
                    .or_else(|| st.windows.values().next())
                    .map(|r| (r.nswindow_ptr, r.surface_view_ptr))
            };
            if let Some((wptr, vptr)) = target {
                if wptr != 0 {
                    unsafe {
                        let win = &*(wptr as *const NSWindow);
                        win.makeKeyAndOrderFront(None);
                        if vptr != 0 {
                            let view = &*(vptr as *const ShellSurfaceView);
                            let _ = win.makeFirstResponder(Some(view));
                            let ctx: *mut AnyObject = msg_send![view, inputContext];
                            if !ctx.is_null() {
                                let _: () = msg_send![ctx, activate];
                            }
                        }
                    }
                }
            }
        }

        /// Reveal any background-restarted windows waiting for deferred fullscreen when the user
        /// switches back to SnailDock (Dock click or Cmd+Tab).
        pub fn reveal_deferred_fullscreen_windows_on_main(_mtm: MainThreadMarker) {
            let pending: Vec<(usize, Option<NSRect>)> = {
                let mut st = host_state().lock();
                let mut out = Vec::new();
                for rec in st.windows.values_mut() {
                    if rec.pending_deferred_fullscreen && !rec.descriptor.is_fullscreen {
                        rec.pending_deferred_fullscreen = false;
                        out.push((rec.nswindow_ptr, rec.deferred_fullscreen_target_frame.take()));
                    }
                }
                out
            };
            for (wptr, target_frame) in pending {
                if wptr == 0 {
                    continue;
                }
                unsafe {
                    let win = &*(wptr as *const NSWindow);
                    if let Some(tf) = target_frame {
                        if !rects_meaningfully_intersect(win.frame(), tf) {
                            win.setFrame_display(tf, false);
                        }
                    }
                    let _: () = msg_send![win, setAlphaValue: 1.0f64];
                    win.makeKeyAndOrderFront(None);
                    if !win.styleMask().contains(Mask::FullScreen) {
                        run_on_main_async(move || {
                            let still_valid = host_state()
                                .lock()
                                .windows
                                .values()
                                .any(|r| r.nswindow_ptr == wptr);
                            if still_valid {
                                let w = &*(wptr as *const NSWindow);
                                if !w.styleMask().contains(Mask::FullScreen) {
                                    w.toggleFullScreen(None);
                                }
                            }
                        });
                    }
                }
            }
        }

        fn install_minimal_app_menu(mtm: MainThreadMarker, app: &NSApplication) {
            if app.mainMenu().is_some() {
                return;
            }
            let main_menu = NSMenu::new(mtm);
            let app_item = NSMenuItem::new(mtm);
            let app_menu = NSMenu::initWithTitle(mtm.alloc::<NSMenu>(), &ns("SnailDock"));
            let quit_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc::<NSMenuItem>(),
                    &ns("Quit SnailDock"),
                    Some(sel!(terminate:)),
                    &ns("q"),
                )
            };
            app_menu.addItem(&quit_item);
            app_item.setSubmenu(Some(&app_menu));
            main_menu.addItem(&app_item);
            app.setMainMenu(Some(&main_menu));
        }

        #[allow(clippy::too_many_arguments)]
        fn create_window_on_main(
            mtm: MainThreadMarker,
            kind: &str,
            title: &str,
            width: f32,
            height: f32,
            fullscreen: bool,
            borderless_fullscreen: bool,
            saved_frame: Option<[f64; 4]>,
            target_display_uuid: Option<&str>,
            silent: bool,
            defer_fullscreen_until_active: bool,
        ) -> Result<RemoteWindowDescriptor> {
            let screens = NSScreen::screens(mtm);
            let default_screen = NSScreen::mainScreen(mtm)
                .or_else(|| (screens.count() > 0).then(|| screens.objectAtIndex(0)));
            let valid_saved = saved_frame.and_then(|[sx, sy, sw, sh]| {
                (sx.is_finite()
                    && sy.is_finite()
                    && sw.is_finite()
                    && sh.is_finite()
                    && sw >= 480.0
                    && sh >= 360.0)
                    .then_some(NSRect::new(NSPoint::new(sx, sy), NSSize::new(sw, sh)))
            });

            let mut matched: Option<(NSRect, f32, u32, Option<String>)> = None;

            // Priority 1: Explicitly match the saved monitor UUID so background relaunches
            // stay anchored to an external display instead of jumping to the active mainScreen.
            if let Some(want_uuid) = target_display_uuid.filter(|s| !s.trim().is_empty()) {
                for idx in 0..screens.count() {
                    let scr = screens.objectAtIndex(idx);
                    if let Some(su) = nsscreen_uuid(&scr) {
                        if su.eq_ignore_ascii_case(want_uuid) {
                            let vf = scr.visibleFrame();
                            let rect = valid_saved
                                .filter(|r| rects_meaningfully_intersect(*r, vf))
                                .map(|r| clamp_rect_into_visible(r, vf))
                                .unwrap_or_else(|| {
                                    centered_rect_in_visible(width as f64, height as f64, vf)
                                });
                            matched = Some((
                                rect,
                                scr.backingScaleFactor() as f32,
                                idx as u32 + 1,
                                Some(su),
                            ));
                            break;
                        }
                    }
                }
            }

            // Priority 2: Match whichever attached display intersects `saved_frame`.
            if matched.is_none() {
                if let Some(r) = valid_saved {
                    for idx in 0..screens.count() {
                        let scr = screens.objectAtIndex(idx);
                        let vf = scr.visibleFrame();
                        if rects_meaningfully_intersect(r, vf) {
                            matched = Some((
                                clamp_rect_into_visible(r, vf),
                                scr.backingScaleFactor() as f32,
                                idx as u32 + 1,
                                nsscreen_uuid(&scr),
                            ));
                            break;
                        }
                    }
                }
            }

            let (rect, scale, display_id, matched_uuid) = if let Some(m) = matched {
                m
            } else {
                let scale = default_screen
                    .as_ref()
                    .map_or(2.0, |s| s.backingScaleFactor() as f32);
                let sframe = default_screen.as_ref().map_or(
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)),
                    |s| s.visibleFrame(),
                );
                let disp_id = default_screen
                    .as_deref()
                    .and_then(|s| display_index_for_screen(mtm, s))
                    .map_or(1, |idx| idx as u32 + 1);
                let uuid = default_screen.as_deref().and_then(nsscreen_uuid);
                (
                    centered_rect_in_visible(width as f64, height as f64, sframe),
                    scale,
                    disp_id,
                    uuid,
                )
            };
            let is_dialog = kind == "dialog"
                || title == "关于 SnailDock"
                || title.eq_ignore_ascii_case("About SnailDock");
            let w = rect.size.width;
            let h = rect.size.height;
            let style = if borderless_fullscreen && !is_dialog {
                Mask::Borderless
            } else if is_dialog {
                Mask::Titled | Mask::Closable | Mask::FullSizeContentView
            } else {
                Mask::Titled
                    | Mask::Closable
                    | Mask::Miniaturizable
                    | Mask::Resizable
                    | Mask::FullSizeContentView
            };
            let win = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc::<NSWindow>(),
                    rect,
                    style,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            win.setTitle(&ns(title));
            win.setTitlebarAppearsTransparent(true);
            win.setTitleVisibility(NSWindowTitleVisibility::Hidden);
            win.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                0.07, 0.08, 0.11, 1.0,
            )));
            if is_dialog {
                // Lock compact dialog dimensions (e.g. About 460×340) and mark as
                // `FullScreenAuxiliary` + `NSWindowTabbingModeDisallowed` so macOS floats it
                // cleanly over an active native Fullscreen Space instead of fullscreening it.
                win.setContentMinSize(NSSize::new(w, h));
                win.setContentMaxSize(NSSize::new(w, h));
                unsafe {
                    let _: () = msg_send![&*win, setTabbingMode: 2isize];
                }
                win.setCollectionBehavior(
                    (win.collectionBehavior() & !Coll::FullScreenPrimary)
                        | Coll::FullScreenAuxiliary
                        | Coll::MoveToActiveSpace,
                );
            } else {
                win.setContentMinSize(NSSize::new(w.min(480.0), h.min(360.0)));
                if kind != "main" {
                    unsafe {
                        let _: () = msg_send![&*win, setTabbingMode: 2isize];
                    }
                }
                win.setCollectionBehavior(win.collectionBehavior() | Coll::FullScreenPrimary);
            }
            win.setAcceptsMouseMovedEvents(true);

            let view_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h));
            let view: Retained<ShellSurfaceView> = unsafe {
                let alloc = mtm.alloc::<ShellSurfaceView>();
                msg_send![alloc, initWithFrame: view_rect]
            };
            // Make `ShellSurfaceView` a true layer-hosting view (`setLayer:` BEFORE `setWantsLayer:YES`)
            // so AppKit never replaces `layer.contents` with a blank backing store.
            unsafe {
                if let Some(ca_layer_cls) = AnyClass::get(c"CALayer") {
                    let layer: *mut AnyObject = msg_send![ca_layer_cls, layer];
                    if !layer.is_null() {
                        let _: () = msg_send![layer, setOpaque: Bool::YES];
                        let _: () = msg_send![layer, setContentsGravity: &*ns("resize")];
                        let _: () = msg_send![&*view, setLayer: layer];
                    }
                }
            }
            view.setWantsLayer(true);
            let delegate: Retained<ShellWindowDelegate> = unsafe {
                let alloc = ShellWindowDelegate::alloc();
                msg_send![alloc, init]
            };
            unsafe {
                let _: () = msg_send![&*win, setDelegate: &*delegate];
            }
            win.setContentView(Some(&view));
            let _ = win.makeFirstResponder(Some(&view));
            // Explicitly commit the target multi-monitor screen-space frame before ordering so
            // AppKit does not silently constrain a freshly-created window onto `mainScreen`.
            win.setFrame_display(rect, false);
            if silent {
                // Place the replacement window quietly behind existing apps without activating
                // or calling `toggleFullScreen:` (which steals focus / switches macOS Spaces).
                win.orderBack(None);
                // Guard against macOS WindowServer nudging a freshly-ordered background window
                // onto the currently active display: re-anchor to the target screen without focus.
                if !rects_meaningfully_intersect(win.frame(), rect) {
                    win.setFrame_display(rect, false);
                }
            } else {
                win.makeKeyAndOrderFront(None);
                if fullscreen && !borderless_fullscreen && !is_dialog {
                    win.toggleFullScreen(None);
                }
            }
            let initial_frame = win.frame();

            let wid = host_state().lock().next_wid.fetch_add(1, Ordering::AcqRel);
            snaildock_platform::bind_macos_window_uid_with_size_hint(
                wid,
                !silent,
                w as f32,
                h as f32,
            );
            let effective_fs = if is_dialog {
                false
            } else if silent {
                borderless_fullscreen
            } else {
                fullscreen
            };
            let stored_kind = if is_dialog {
                "dialog".to_string()
            } else {
                kind.to_string()
            };
            let desc = RemoteWindowDescriptor {
                window_id: wid,
                kind: stored_kind,
                title: title.to_string(),
                x: initial_frame.origin.x as f32,
                y: initial_frame.origin.y as f32,
                logical_width: initial_frame.size.width as f32,
                logical_height: initial_frame.size.height as f32,
                scale_factor: scale,
                is_fullscreen: effective_fs,
                is_borderless_fullscreen: borderless_fullscreen && !is_dialog,
                is_active: !silent,
                is_minimized: false,
                is_dark_mode: current_dark_mode(),
                display_id,
            };
            let wptr = Retained::into_raw(win) as usize;
            let vptr = Retained::into_raw(view) as usize;
            let dptr = Retained::into_raw(delegate) as usize;
            let defer_fs =
                !is_dialog && silent && defer_fullscreen_until_active && !borderless_fullscreen;
            let mut st = host_state().lock();
            st.view_to_wid.insert(vptr, wid);
            st.win_to_wid.insert(wptr, wid);
            st.windows.insert(
                wid,
                HostedWindowRecord {
                    descriptor: desc.clone(),
                    nswindow_ptr: wptr,
                    surface_view_ptr: vptr,
                    delegate_ptr: dptr,
                    presented_surface: None,
                    presented_logical_size: (
                        initial_frame.size.width as f32,
                        initial_frame.size.height as f32,
                    ),
                    presented_scale: scale,
                    present_epoch: 0,
                    ime_anchor: CachedImeAnchor {
                        focused: !silent,
                        caret_x: 24.0,
                        caret_y: 64.0,
                        caret_w: 8.0,
                        caret_h: 20.0,
                        ..Default::default()
                    },
                    pre_borderless_frame: None,
                    pre_fullscreen_frame: Some(initial_frame),
                    last_display_uuid: matched_uuid,
                    pending_deferred_fullscreen: defer_fs,
                    deferred_fullscreen_target_frame: defer_fs.then_some(rect),
                },
            );
            Ok(desc)
        }

        pub fn run_event_loop(mtm: MainThreadMarker, silent: bool) {
            // Start 60Hz VSync tick timer on the AppKit main runloop to pace Worker frames cleanly.
            let target: Retained<ShellWindowDelegate> = unsafe {
                let alloc = ShellWindowDelegate::alloc();
                msg_send![alloc, init]
            };
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    1.0 / 60.0,
                    &target,
                    sel!(onVsyncTick:),
                    None,
                    true,
                )
            };
            let app = NSApplication::sharedApplication(mtm);
            if !silent {
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
            }
            app.run();
            timer.invalidate();
            drop(target);
        }
    }

    /// Execute closure asynchronously on the macOS AppKit main queue via GCD.
    fn run_on_main_async<F: FnOnce() + Send + 'static>(f: F) {
        #[link(name = "System")]
        unsafe extern "C" {
            static _dispatch_main_q: c_void;
            fn dispatch_async_f(
                queue: *const c_void,
                context: *mut c_void,
                work: extern "C" fn(*mut c_void),
            );
        }
        extern "C" fn trampoline<F: FnOnce() + Send + 'static>(ctx: *mut c_void) {
            let boxed = unsafe { Box::from_raw(ctx.cast::<F>()) };
            boxed();
        }
        let ctx = Box::into_raw(Box::new(f)).cast::<c_void>();
        unsafe {
            dispatch_async_f(&_dispatch_main_q as *const c_void, ctx, trampoline::<F>);
        }
    }

    /// Execute closure synchronously on the macOS AppKit main thread (directly if already on main,
    /// otherwise via GCD main queue + channel).
    fn run_on_main_sync<R: Send + 'static>(f: impl FnOnce(MainThreadMarker) -> R + Send + 'static) -> R {
        if let Some(mtm) = MainThreadMarker::new() {
            return f(mtm);
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        run_on_main_async(move || {
            let mtm = MainThreadMarker::new().expect("GCD main queue must run on main thread");
            let _ = tx.send(f(mtm));
        });
        rx.recv().expect("main thread synchronous dispatch closed")
    }

    fn resolve_dialog_host_window(app: &NSApplication) -> Option<Retained<NSWindow>> {
        let is_hosted = |w: &Retained<NSWindow>| {
            let ptr = (&**w as *const NSWindow) as usize;
            w.isVisible()
                && !w.isMiniaturized()
                && host_state().lock().win_to_wid.contains_key(&ptr)
        };
        app.keyWindow()
            .filter(is_hosted)
            .or_else(|| app.mainWindow().filter(is_hosted))
    }

    impl ShellPresenter for MacOsShellPresenter {
        fn displays(&self) -> Vec<RemoteDisplayInfo> {
            run_on_main_sync(|mtm| {
                let screens = NSScreen::screens(mtm);
                let meta: Vec<(f32, Option<String>)> = (0..screens.count())
                    .map(|i| {
                        let s = screens.objectAtIndex(i);
                        (s.backingScaleFactor() as f32, nsscreen_uuid(&s))
                    })
                    .collect();
                snaildock_platform::list_macos_displays()
                    .into_iter()
                    .map(|d| {
                        let (scale, uuid_opt) = meta
                            .get(d.index)
                            .cloned()
                            .unwrap_or((2.0, None));
                        RemoteDisplayInfo {
                            display_id: d.index as u32 + 1,
                            uuid: uuid_opt.unwrap_or(d.display_key),
                            x: d.x as f32,
                            y: d.y as f32,
                            width: d.width as f32,
                            height: d.height as f32,
                            scale_factor: scale,
                            is_primary: d.is_main,
                        }
                    })
                    .collect()
            })
        }

        fn windows(&self) -> Vec<RemoteWindowDescriptor> {
            host_state()
                .lock()
                .windows
                .values()
                .map(|r| r.descriptor.clone())
                .collect()
        }

        fn present_surface(
            &self,
            window_id: u64,
            _worker_id: u64,
            surface: Arc<SharedPixelSurface>,
            logical_width: f32,
            logical_height: f32,
            scale_factor: f32,
            _frame_seq: u64,
            _resize_token: u64,
        ) {
            let (view_ptr, expected_present_epoch) = {
                let mut st = host_state().lock();
                let Some(rec) = st.windows.get_mut(&window_id) else {
                    return;
                };
                rec.present_epoch = rec.present_epoch.saturating_add(1);
                rec.presented_surface = Some(Arc::clone(&surface));
                rec.presented_logical_size = (logical_width, logical_height);
                rec.presented_scale = scale_factor;
                (rec.surface_view_ptr, rec.present_epoch)
            };
            if view_ptr == 0 {
                return;
            }
            let _keep_alive = surface;
            run_on_main_async(move || {
                let surface_guard = _keep_alive;
                let still_valid = host_state()
                    .lock()
                    .windows
                    .get(&window_id)
                    .is_some_and(|r| {
                        r.surface_view_ptr == view_ptr
                            && r.present_epoch == expected_present_epoch
                    });
                if !still_valid {
                    return;
                }
                unsafe {
                    apply_surface_to_view_layer_on_main(
                        view_ptr,
                        &surface_guard,
                        logical_width,
                        logical_height,
                        scale_factor,
                        false,
                    );
                }
            });
        }

        fn update_ime_anchor(
            &self,
            window_id: u64,
            focused: bool,
            caret_x: f32,
            caret_y: f32,
            caret_w: f32,
            caret_h: f32,
            _has_marked_text: bool,
        ) {
            let mut discard_view: Option<usize> = None;
            let mut invalidate_view: Option<usize> = None;
            {
                let mut st = host_state().lock();
                if let Some(rec) = st.windows.get_mut(&window_id) {
                    let was_focused = rec.ime_anchor.focused;
                    let moved = (rec.ime_anchor.caret_x - caret_x).abs() > 1.0
                        || (rec.ime_anchor.caret_y - caret_y).abs() > 1.0;
                    rec.ime_anchor.focused = focused;
                    if focused {
                        rec.ime_anchor.caret_x = caret_x;
                        rec.ime_anchor.caret_y = caret_y;
                        rec.ime_anchor.caret_w = caret_w;
                        rec.ime_anchor.caret_h = caret_h;
                        if moved && rec.ime_anchor.has_marked_text && rec.surface_view_ptr != 0 {
                            invalidate_view = Some(rec.surface_view_ptr);
                        }
                    } else {
                        if was_focused && rec.ime_anchor.has_marked_text && rec.surface_view_ptr != 0 {
                            discard_view = Some(rec.surface_view_ptr);
                        }
                        rec.ime_anchor.has_marked_text = false;
                        rec.ime_anchor.marked_utf16_len = 0;
                        rec.ime_anchor.marked_sel_loc = 0;
                        rec.ime_anchor.marked_sel_len = 0;
                    }
                }
            }
            if let Some(vptr) = discard_view {
                run_on_main_async(move || {
                    let valid = host_state()
                        .lock()
                        .windows
                        .get(&window_id)
                        .is_some_and(|r| r.surface_view_ptr == vptr);
                    if valid {
                        unsafe {
                            let view = &*(vptr as *const NSView);
                            let ctx: *mut AnyObject = msg_send![view, inputContext];
                            if !ctx.is_null() {
                                let _: () = msg_send![ctx, discardMarkedText];
                            }
                        }
                    }
                });
            } else if let Some(vptr) = invalidate_view {
                run_on_main_async(move || {
                    let valid = host_state()
                        .lock()
                        .windows
                        .get(&window_id)
                        .is_some_and(|r| r.surface_view_ptr == vptr);
                    if valid {
                        unsafe {
                            let view = &*(vptr as *const NSView);
                            let ctx: *mut AnyObject = msg_send![view, inputContext];
                            if !ctx.is_null() {
                                let _: () = msg_send![ctx, invalidateCharacterCoordinates];
                            }
                        }
                    }
                });
            }
        }

        fn set_cursor(&self, style: RemoteCursorStyle) {
            run_on_main_async(move || {
                let cur = match style {
                    RemoteCursorStyle::IBeam => NSCursor::IBeamCursor(),
                    RemoteCursorStyle::PointingHand => NSCursor::pointingHandCursor(),
                    RemoteCursorStyle::ClosedHand => NSCursor::closedHandCursor(),
                    RemoteCursorStyle::OpenHand => NSCursor::openHandCursor(),
                    RemoteCursorStyle::ResizeLeftRight | RemoteCursorStyle::ResizeColumn => {
                        #[allow(deprecated)]
                        NSCursor::resizeLeftRightCursor()
                    }
                    RemoteCursorStyle::ResizeUpDown | RemoteCursorStyle::ResizeRow => {
                        #[allow(deprecated)]
                        NSCursor::resizeUpDownCursor()
                    }
                    RemoteCursorStyle::OperationNotAllowed => NSCursor::operationNotAllowedCursor(),
                    RemoteCursorStyle::Arrow => NSCursor::arrowCursor(),
                };
                cur.set();
            });
        }

        fn set_window_title(&self, window_id: u64, title: &str) {
            let wptr = {
                let mut st = host_state().lock();
                let Some(rec) = st.windows.get_mut(&window_id) else {
                    return;
                };
                rec.descriptor.title = title.to_string();
                rec.nswindow_ptr
            };
            let t = title.to_string();
            run_on_main_async(move || unsafe {
                if wptr != 0 {
                    (&*(wptr as *const NSWindow)).setTitle(&ns(&t));
                }
            });
        }

        fn open_window(
            &self,
            kind: &str,
            title: &str,
            width: f32,
            height: f32,
            fullscreen: bool,
            borderless_fullscreen: bool,
        ) -> Result<RemoteWindowDescriptor> {
            let kind = kind.to_string();
            let title = title.to_string();
            run_on_main_sync(move |mtm| {
                let active_display_uuid = {
                    let st = host_state().lock();
                    let rec = st
                        .windows
                        .values()
                        .find(|r| r.descriptor.is_active)
                        .or_else(|| st.windows.values().find(|r| r.descriptor.kind == "main"))
                        .or_else(|| st.windows.values().next());
                    rec.and_then(|r| {
                        (r.nswindow_ptr != 0)
                            .then(|| unsafe { &*(r.nswindow_ptr as *const NSWindow) })
                            .and_then(|w| w.screen())
                            .as_deref()
                            .and_then(nsscreen_uuid)
                            .or_else(|| r.last_display_uuid.clone())
                    })
                };
                Self::create_window_on_main(
                    mtm,
                    &kind,
                    &title,
                    width,
                    height,
                    fullscreen,
                    borderless_fullscreen,
                    None,
                    active_display_uuid.as_deref(),
                    false,
                    false,
                )
            })
        }

        fn close_window(&self, window_id: u64) {
            let rec = host_state().lock().windows.remove(&window_id);
            if let Some(r) = rec {
                host_state().lock().view_to_wid.remove(&r.surface_view_ptr);
                host_state().lock().win_to_wid.remove(&r.nswindow_ptr);
                let wptr = r.nswindow_ptr;
                let dptr = r.delegate_ptr;
                run_on_main_async(move || unsafe {
                    if wptr != 0 {
                        let win = &*(wptr as *const NSWindow);
                        let _: () = msg_send![win, setDelegate: std::ptr::null::<AnyObject>()];
                        win.close();
                    }
                    if dptr != 0 {
                        let _ = Retained::from_raw(dptr as *mut ShellWindowDelegate);
                    }
                });
            }
        }

        fn window_action(&self, window_id: u64, action: RemoteWindowAction) {
            let (wptr, is_dialog) = host_state()
                .lock()
                .windows
                .get(&window_id)
                .map(|r| (r.nswindow_ptr, r.descriptor.kind == "dialog"))
                .unwrap_or((0, false));
            if wptr == 0 {
                return;
            }
            if is_dialog
                && matches!(
                    action,
                    RemoteWindowAction::Minimize
                        | RemoteWindowAction::Zoom
                        | RemoteWindowAction::ToggleFullscreen
                        | RemoteWindowAction::ToggleBorderlessFullscreen
                )
            {
                return;
            }
            run_on_main_async(move || unsafe {
                let win = &*(wptr as *const NSWindow);
                match action {
                    RemoteWindowAction::Activate => win.makeKeyAndOrderFront(None),
                    RemoteWindowAction::Minimize => win.miniaturize(None),
                    RemoteWindowAction::Zoom => win.zoom(None),
                    RemoteWindowAction::ToggleFullscreen => win.toggleFullScreen(None),
                    RemoteWindowAction::ToggleBorderlessFullscreen => {
                        let mut st = host_state().lock();
                        if let Some(rec) = st.windows.get_mut(&window_id) {
                            if let Some(prev) = rec.pre_borderless_frame.take() {
                                win.setStyleMask(
                                    Mask::Titled
                                        | Mask::Closable
                                        | Mask::Miniaturizable
                                        | Mask::Resizable
                                        | Mask::FullSizeContentView,
                                );
                                win.setFrame_display(prev, true);
                                rec.descriptor.is_borderless_fullscreen = false;
                                rec.descriptor.is_fullscreen = false;
                            } else if let Some(scr) = win.screen() {
                                rec.pre_borderless_frame = Some(win.frame());
                                win.setStyleMask(Mask::Borderless);
                                win.setFrame_display(scr.frame(), true);
                                rec.descriptor.is_borderless_fullscreen = true;
                                rec.descriptor.is_fullscreen = true;
                            }
                        }
                    }
                    RemoteWindowAction::StartMove => {}
                }
            });
        }

        fn sync_webview(
            &self,
            window_id: u64,
            visible: bool,
            x: f32,
            y: f32,
            w: f32,
            h: f32,
            url: Option<&str>,
            dark: bool,
        ) {
            let url_owned = url.map(str::to_string);
            run_on_main_async(move || {
                snaildock_platform::sync_preview_webview_for_window(
                    window_id,
                    visible,
                    x,
                    y,
                    w,
                    h,
                    url_owned.as_deref(),
                );
                let bg = if dark { "#12151e" } else { "#f7f8fb" };
                let fg = if dark { "#e6ecf8" } else { "#1a1f2e" };
                snaildock_platform::sync_preview_webview_theme(window_id, dark, bg, fg);
            });
        }

        fn clipboard_write(&self, text: &str) {
            let t = text.to_string();
            run_on_main_async(move || {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                let _ = pb.setString_forType(&ns(&t), &ns("public.utf8-plain-text"));
            });
        }

        fn haptic_feedback(&self) {
            run_on_main_async(snaildock_platform::perform_haptic_feedback);
        }

        fn open_external_url(&self, url: &str) {
            snaildock_platform::open_external_url(url);
        }

        fn reveal_in_finder(&self, path: &str) {
            snaildock_platform::reveal_in_finder(Path::new(path));
        }

        fn set_menus(&self, menus: &[RemoteMenu]) {
            if menus.is_empty() {
                return;
            }
            let menus_owned = menus.to_vec();
            run_on_main_async(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                let app = NSApplication::sharedApplication(mtm);
                let target_ptr = ensure_menu_target();
                let main_menu = NSMenu::new(mtm);
                let mut windows_menu: Option<Retained<NSMenu>> = None;
                for m in &menus_owned {
                    let sub = build_nsmenu(mtm, m, target_ptr);
                    let top = NSMenuItem::new(mtm);
                    top.setTitle(&ns(&m.name));
                    top.setSubmenu(Some(&sub));
                    main_menu.addItem(&top);
                    if m.name == "Window" || m.name == "窗口" {
                        windows_menu = Some(sub);
                    }
                }
                app.setMainMenu(Some(&main_menu));
                if let Some(wm) = windows_menu {
                    app.setWindowsMenu(Some(&wm));
                }
                snaildock_platform::apply_macos_native_menu_polish();
            });
        }

        fn prompt_for_paths(
            &self,
            files: bool,
            directories: bool,
            multiple: bool,
            prompt: Option<&str>,
            on_done: Box<dyn FnOnce(Option<Vec<String>>) + Send + 'static>,
        ) {
            let prompt_owned = prompt.map(str::to_string);
            let cb_cell = Arc::new(Mutex::new(Some(on_done)));
            let cb_fallback = Arc::clone(&cb_cell);
            run_on_main_async(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    if let Some(cb) = cb_fallback.lock().take() {
                        cb(None);
                    }
                    return;
                };
                let app = NSApplication::sharedApplication(mtm);
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
                let host_win = resolve_dialog_host_window(&app);
                if let Some(ref win) = host_win {
                    if let Some(sheet) = win.attachedSheet() {
                        sheet.makeKeyAndOrderFront(None);
                        if let Some(cb) = cb_fallback.lock().take() {
                            cb(None);
                        }
                        return;
                    }
                }
                let panel = NSOpenPanel::openPanel(mtm);
                panel.setCanChooseFiles(files);
                panel.setCanChooseDirectories(directories);
                panel.setAllowsMultipleSelection(multiple);
                panel.setCanCreateDirectories(true);
                panel.setResolvesAliases(false);
                if let Some(ref p) = prompt_owned {
                    if !p.trim().is_empty() {
                        panel.setMessage(Some(&ns(p)));
                    }
                }
                let panel_slot = std::cell::RefCell::new(Some(panel.clone()));
                let cb_handler = Arc::clone(&cb_cell);
                let block = RcBlock::new(move |response: NSModalResponse| {
                    let panel_owned = panel_slot.borrow_mut().take();
                    let result = if response == NSModalResponseOK {
                        let mut out = Vec::new();
                        if let Some(ref p) = panel_owned {
                            let urls = p.URLs();
                            for i in 0..urls.count() {
                                let url = urls.objectAtIndex(i);
                                if url.isFileURL() {
                                    if let Some(path) = url.path() {
                                        out.push(path.to_string());
                                    }
                                }
                            }
                        }
                        Some(out)
                    } else {
                        None
                    };
                    if let Some(cb) = cb_handler.lock().take() {
                        cb(result);
                    }
                });
                if let Some(ref win) = host_win {
                    panel.beginSheetModalForWindow_completionHandler(win, &block);
                } else {
                    panel.beginWithCompletionHandler(&block);
                }
            });
        }

        fn prompt_for_new_path(
            &self,
            directory: &str,
            suggested_name: Option<&str>,
            on_done: Box<dyn FnOnce(Option<String>) + Send + 'static>,
        ) {
            let dir_owned = directory.to_string();
            let name_owned = suggested_name.map(str::to_string);
            let cb_cell = Arc::new(Mutex::new(Some(on_done)));
            let cb_fallback = Arc::clone(&cb_cell);
            run_on_main_async(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    if let Some(cb) = cb_fallback.lock().take() {
                        cb(None);
                    }
                    return;
                };
                let app = NSApplication::sharedApplication(mtm);
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
                let host_win = resolve_dialog_host_window(&app);
                if let Some(ref win) = host_win {
                    if let Some(sheet) = win.attachedSheet() {
                        sheet.makeKeyAndOrderFront(None);
                        if let Some(cb) = cb_fallback.lock().take() {
                            cb(None);
                        }
                        return;
                    }
                }
                let panel = NSSavePanel::savePanel(mtm);
                if !dir_owned.trim().is_empty() {
                    let url = NSURL::fileURLWithPath_isDirectory(&ns(&dir_owned), true);
                    panel.setDirectoryURL(Some(&url));
                }
                if let Some(ref name) = name_owned {
                    panel.setNameFieldStringValue(&ns(name));
                }
                panel.setCanCreateDirectories(true);
                let panel_slot = std::cell::RefCell::new(Some(panel.clone()));
                let cb_handler = Arc::clone(&cb_cell);
                let block = RcBlock::new(move |response: NSModalResponse| {
                    let panel_owned = panel_slot.borrow_mut().take();
                    let result = if response == NSModalResponseOK {
                        panel_owned.and_then(|p| {
                            let url = p.URL()?;
                            url.isFileURL()
                                .then(|| url.path().map(|s| s.to_string()))
                                .flatten()
                        })
                    } else {
                        None
                    };
                    if let Some(cb) = cb_handler.lock().take() {
                        cb(result);
                    }
                });
                if let Some(ref win) = host_win {
                    panel.beginSheetModalForWindow_completionHandler(win, &block);
                } else {
                    panel.beginWithCompletionHandler(&block);
                }
            });
        }

        fn hide_all_windows_immediately(&self) {
            run_on_main_sync(|_mtm| {
                let wptrs: Vec<usize> = host_state()
                    .lock()
                    .windows
                    .values()
                    .map(|r| r.nswindow_ptr)
                    .filter(|&p| p != 0)
                    .collect();
                unsafe {
                    if let Some(cat) = AnyClass::get(c"CATransaction") {
                        let _: () = msg_send![cat, begin];
                        let _: () = msg_send![cat, setDisableActions: Bool::YES];
                    }
                    for wptr in wptrs {
                        let win = &*(wptr as *const NSWindow);
                        let _: () = msg_send![win, setAnimationBehavior: 2isize];
                        win.orderOut(None);
                    }
                    if let Some(cat) = AnyClass::get(c"CATransaction") {
                        let _: () = msg_send![cat, commit];
                        let _: () = msg_send![cat, flush];
                    }
                }
            });
        }

        fn request_fast_relay_exit(&self) {
            self.hide_all_windows_immediately();
            run_on_main_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(mtm).terminate(None);
                }
            });
            // Safety backstop: if an AppKit modal/tracking loop delays `terminate:` after relay
            // handoff has already completed and flushed, exit cleanly within 250ms so the new
            // Shell promotes to `Regular` immediately.
            let _ = std::thread::Builder::new()
                .name("shell-relay-exit-watchdog".into())
                .spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    std::process::exit(0);
                });
        }

        fn request_quit(&self) {
            run_on_main_async(|| {
                let orch = host_state().lock().orchestrator.clone();
                if let Some(o) = orch {
                    o.shutdown_all();
                }
                if let Some(mtm) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(mtm).terminate(None);
                }
            });
        }

        fn is_app_active(&self) -> bool {
            run_on_main_sync(|mtm| NSApplication::sharedApplication(mtm).isActive())
        }

        fn capture_primary_window_relaunch_state(&self) -> Option<ShellRelaunchState> {
            run_on_main_sync(|_mtm| {
                let st = host_state().lock();
                let rec = st
                    .windows
                    .values()
                    .find(|r| r.descriptor.kind == "main")
                    .or_else(|| st.windows.values().next())?;
                let is_fs = rec.descriptor.is_fullscreen || rec.pending_deferred_fullscreen;
                let is_borderless = rec.descriptor.is_borderless_fullscreen;
                let is_min = rec.descriptor.is_minimized;
                let live_win = (rec.nswindow_ptr != 0)
                    .then(|| unsafe { &*(rec.nswindow_ptr as *const NSWindow) });
                let live_screen = live_win.and_then(|w| w.screen());
                let live_display_uuid = live_screen
                    .as_deref()
                    .and_then(nsscreen_uuid)
                    .or_else(|| rec.last_display_uuid.clone());

                let frame = if is_fs && !is_borderless {
                    if let Some(ref scr) = live_screen {
                        let vf = scr.visibleFrame();
                        rec.pre_fullscreen_frame
                            .filter(|r| rects_meaningfully_intersect(*r, vf))
                            .or_else(|| {
                                let (pw, ph) = rec.pre_fullscreen_frame.map_or(
                                    (1440.0, 920.0),
                                    |r| (r.size.width, r.size.height),
                                );
                                Some(centered_rect_in_visible(pw, ph, vf))
                            })
                    } else {
                        rec.deferred_fullscreen_target_frame
                            .or(rec.pre_fullscreen_frame)
                    }
                } else if is_borderless {
                    rec.pre_borderless_frame.or(rec.pre_fullscreen_frame)
                } else if let Some(win) = live_win {
                    Some(win.frame())
                } else {
                    rec.pre_fullscreen_frame
                };
                let frame_arr = frame.and_then(|r| {
                    (r.size.width >= 320.0 && r.size.height >= 240.0).then_some([
                        r.origin.x,
                        r.origin.y,
                        r.size.width,
                        r.size.height,
                    ])
                });
                let mut all_windows: Vec<snaildock_domain::WindowRelaunchRecord> = st
                    .windows
                    .values()
                    .map(|wrec| {
                        let w_is_fs = wrec.descriptor.is_fullscreen || wrec.pending_deferred_fullscreen;
                        let w_is_bl = wrec.descriptor.is_borderless_fullscreen;
                        let w_live = (wrec.nswindow_ptr != 0)
                            .then(|| unsafe { &*(wrec.nswindow_ptr as *const NSWindow) });
                        let w_scr = w_live.and_then(|w| w.screen());
                        let w_uuid = w_scr
                            .as_deref()
                            .and_then(nsscreen_uuid)
                            .or_else(|| wrec.last_display_uuid.clone());
                        let w_frame = w_live.map(|w| w.frame()).or(wrec.pre_fullscreen_frame);
                        let wf = w_frame.map_or(
                            [
                                wrec.descriptor.x as f64,
                                wrec.descriptor.y as f64,
                                wrec.descriptor.logical_width as f64,
                                wrec.descriptor.logical_height as f64,
                            ],
                            |r| [r.origin.x, r.origin.y, r.size.width, r.size.height],
                        );
                        snaildock_domain::WindowRelaunchRecord {
                            window_id: wrec.descriptor.window_id,
                            kind: wrec.descriptor.kind.clone(),
                            title: wrec.descriptor.title.clone(),
                            frame: wf,
                            display_id: wrec.descriptor.display_id,
                            display_uuid: w_uuid,
                            was_fullscreen: w_is_fs,
                            was_borderless_fullscreen: w_is_bl,
                            was_minimized: wrec.descriptor.is_minimized,
                            is_active: wrec.descriptor.is_active,
                            is_dark_mode: wrec.descriptor.is_dark_mode,
                        }
                    })
                    .collect();
                all_windows.sort_by_key(|w| w.window_id);
                let focused_window_id = all_windows
                    .iter()
                    .find(|w| w.is_active)
                    .map(|w| w.window_id)
                    .or(Some(rec.descriptor.window_id));
                Some(ShellRelaunchState {
                    frame: frame_arr,
                    display_uuid: live_display_uuid,
                    was_fullscreen: is_fs,
                    was_borderless_fullscreen: is_borderless,
                    was_minimized: is_min,
                    windows: all_windows,
                    focused_window_id,
                    ..Default::default()
                })
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use objc2::runtime::AnyProtocol;
        use objc2::ClassType;

        #[test]
        fn shell_surface_view_conforms_to_nstextinputclient_protocol() {
            let cls = ShellSurfaceView::class();
            let proto = AnyProtocol::get(c"NSTextInputClient")
                .expect("AppKit NSTextInputClient protocol must be loaded");
            assert!(
                cls.conforms_to(proto),
                "SnailDockShellSurfaceView MUST formally conform to NSTextInputClient so NSView.inputContext is non-nil"
            );
            for sel in [
                sel!(insertText:replacementRange:),
                sel!(setMarkedText:selectedRange:replacementRange:),
                sel!(unmarkText),
                sel!(doCommandBySelector:),
                sel!(hasMarkedText),
                sel!(selectedRange),
                sel!(markedRange),
                sel!(validAttributesForMarkedText),
                sel!(attributedSubstringForProposedRange:actualRange:),
                sel!(characterIndexForPoint:),
                sel!(firstRectForCharacterRange:actualRange:),
            ] {
                assert!(
                    cls.responds_to(sel),
                    "SnailDockShellSurfaceView must respond to {sel:?}"
                );
            }
        }
    }
}
