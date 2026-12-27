/// Pure helper used by tests and runtime to check whether a rect + url warrant displaying a WebView.
pub fn should_show_webview(visible: bool, w: f32, h: f32, url: Option<&str>) -> bool {
    visible && !url.unwrap_or("").trim().is_empty() && w > 24.0 && h > 24.0
}

fn sanitize_theme_hex(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("#{trimmed}")
    } else {
        fallback.to_string()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Mutex, OnceLock};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel, MainThreadMarker};
    use objc2_app_kit::{NSResponder, NSView, NSWindow};
    use objc2_foundation::{NSNumber, NSPoint, NSRect, NSSize, NSURLRequest, NSURL};
    use objc2_web_kit::{WKWebView, WKWebViewConfiguration};

    use super::{sanitize_theme_hex, should_show_webview};
    use crate::lock_cell;
    use crate::macos_appkit::{for_each_window, lookup_bound_nswindow_ptr, ns, win_ptr};

    const PAUSE_MEDIA_JS: &str =
        "document.querySelectorAll('video,audio').forEach(m=>{try{m.pause();}catch(e){}});";

    #[derive(Default)]
    struct OverlayState {
        host_ptr: usize,
        wv_ptr: usize,
        last_url: String,
        last_visible: bool,
        last_rect: [i32; 4],
        last_dark: Option<bool>,
    }

    static OVERLAYS: OnceLock<Mutex<HashMap<u64, OverlayState>>> = OnceLock::new();

    unsafe fn eval_js(wv: &WKWebView, js: &str) {
        wv.evaluateJavaScript_completionHandler(&ns(js), None);
    }

    unsafe fn without_ca_actions(f: impl FnOnce()) {
        if let Some(cls) = AnyClass::get(c"CATransaction") {
            let _: () = msg_send![cls, begin];
            let _: () = msg_send![cls, setDisableActions: Bool::YES];
            f();
            let _: () = msg_send![cls, commit];
        } else {
            f();
        }
    }

    unsafe fn drop_wv(ptr: usize) {
        if let Some(wv) = (ptr != 0)
            .then(|| Retained::from_raw(ptr as *mut WKWebView))
            .flatten()
        {
            wv.removeFromSuperview();
        }
    }

    unsafe fn deactivate_webview(ptr: usize, host_fb: Option<Retained<NSWindow>>, destroy: bool) {
        if ptr == 0 {
            return;
        }
        let wv = &*(ptr as *const WKWebView);
        let host = wv.window().or(host_fb);
        eval_js(wv, PAUSE_MEDIA_JS);
        restore_host_first_responder_if_needed(host.as_deref(), Some(wv));
        if destroy {
            drop_wv(ptr);
        } else {
            wv.setHidden(true);
        }
    }

    pub(super) unsafe fn find_gpui_responder_view(
        content_view: Option<&NSView>,
        excluding: *const NSView,
    ) -> Option<Retained<NSView>> {
        let cv = content_view?;
        let cv_ptr: *const NSView = cv;
        if let Some(cls) = AnyClass::get(c"GPUIView") {
            let is_gpui = |v: &NSView| -> bool { msg_send![v, isKindOfClass: cls] };
            if cv_ptr != excluding && is_gpui(cv) {
                return Retained::retain(cv_ptr as *mut NSView);
            }
            let subs = cv.subviews();
            if let Some(s) = (0..subs.count())
                .map(|i| subs.objectAtIndex(i))
                .find(|s| !std::ptr::eq(&**s as *const NSView, excluding) && is_gpui(s))
            {
                return Some(s);
            }
        }
        (cv_ptr != excluding)
            .then(|| Retained::retain(cv_ptr as *mut NSView))
            .flatten()
    }

    /// Transfer first-responder ownership from a `WKWebView` back to GPUI's `GPUIView` strictly
    /// via `-[NSWindow makeFirstResponder:]` (never `resignFirstResponder` directly).
    pub(super) unsafe fn restore_host_first_responder_if_needed(
        host: Option<&NSWindow>,
        wv: Option<&WKWebView>,
    ) {
        let (Some(host), Some(wv)) = (host, wv) else {
            return;
        };
        let Some(fr) = host.firstResponder() else {
            return;
        };
        let wv_view: &NSView = wv;
        let same = (&*fr as *const NSResponder).cast::<AnyObject>()
            == (wv as *const WKWebView).cast::<AnyObject>();
        if same
            || fr
                .downcast_ref::<NSView>()
                .is_some_and(|v| v.isDescendantOf(wv_view))
        {
            let target = find_gpui_responder_view(host.contentView().as_deref(), wv_view);
            if !target
                .as_deref()
                .is_some_and(|v| host.makeFirstResponder(Some(v)))
            {
                let _ = host.makeFirstResponder(None);
            }
        }
    }

    unsafe fn ensure_webview(
        mtm: MainThreadMarker,
        existing_ptr: usize,
        cv: &NSView,
        frame: NSRect,
    ) -> (Retained<WKWebView>, usize, bool) {
        if existing_ptr == 0 {
            let cfg = WKWebViewConfiguration::new(mtm);
            let v = WKWebView::initWithFrame_configuration(mtm.alloc::<WKWebView>(), frame, &cfg);
            if msg_send![&*v, respondsToSelector: sel!(_setDrawsBackground:)] {
                let _: () = msg_send![&*v, _setDrawsBackground: Bool::NO];
            } else {
                let (no, key) = (NSNumber::new_bool(false), ns("drawsBackground"));
                let _: () = msg_send![&*v, setValue: &*no, forKey: &*key];
            }
            cv.addSubview(&v);
            let owned = Retained::into_raw(v.clone()) as usize;
            (v, owned, true)
        } else {
            let raw = existing_ptr as *mut WKWebView;
            let v = Retained::retain(raw).expect("valid retained WKWebView");
            if v.superview()
                .is_none_or(|sv| !std::ptr::eq(&*sv as *const NSView, cv as *const NSView))
            {
                v.removeFromSuperview();
                cv.addSubview(&v);
            }
            (v, existing_ptr, false)
        }
    }

    pub fn sync_preview_webview_for_window(
        window_key: u64,
        visible: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        url: Option<&str>,
    ) {
        if crate::is_remote_worker_mode() {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let url_str = url.unwrap_or("").trim();
        let show = should_show_webview(visible, w, h, Some(url_str));
        let qrect = [x, y, w, h].map(|v| v.round() as i32);
        if !show {
            let already_hidden = !lock_cell(&OVERLAYS)
                .get(&window_key)
                .is_some_and(|e| e.wv_ptr != 0 && e.last_visible);
            if already_hidden {
                return;
            }
        }
        let (mut live, mut cands) = (HashSet::new(), Vec::new());
        for_each_window(mtm, |win| {
            let p = win_ptr(win);
            live.insert(p);
            let sz = win.frame().size;
            if sz.width > 240.0 && sz.height > 200.0 {
                cands.push((p, win.isKeyWindow()));
            }
        });
        let mut stale_ptrs = Vec::new();
        let mut hide_target: Option<(Retained<WKWebView>, Option<Retained<NSWindow>>)> = None;
        let show_plan: Option<(usize, usize, bool, [i32; 4], String)>;
        {
            let mut map = lock_cell(&OVERLAYS);
            map.retain(|_, st| {
                let keep = st.host_ptr == 0 || live.contains(&st.host_ptr);
                if !keep && st.wv_ptr != 0 {
                    stale_ptrs.push(st.wv_ptr);
                }
                keep
            });
            if !show {
                if let Some(e) = map
                    .get_mut(&window_key)
                    .filter(|e| e.wv_ptr != 0 && e.last_visible)
                {
                    let wv = unsafe { Retained::retain(e.wv_ptr as *mut WKWebView) };
                    let fb = live
                        .contains(&e.host_ptr)
                        .then(|| unsafe { Retained::retain(e.host_ptr as *mut NSWindow) })
                        .flatten();
                    if let Some(wv) = wv {
                        hide_target = Some((wv, fb));
                    }
                    e.last_visible = false;
                }
                show_plan = None;
            } else {
                let taken: HashSet<usize> = map
                    .iter()
                    .filter(|(&k, s)| k != window_key && s.host_ptr != 0)
                    .map(|(_, s)| s.host_ptr)
                    .collect();
                let host_ptr = map
                    .get(&window_key)
                    .map(|s| s.host_ptr)
                    .filter(|p| *p != 0 && live.contains(p))
                    .or_else(|| {
                        lookup_bound_nswindow_ptr(window_key)
                            .filter(|p| live.contains(p) && !taken.contains(p))
                    })
                    .or_else(|| {
                        cands
                            .iter()
                            .min_by_key(|(p, k)| (taken.contains(p), !*k))
                            .map(|(p, _)| *p)
                    });
                show_plan = host_ptr.and_then(|hp| {
                    let e = map.entry(window_key).or_default();
                    e.host_ptr = hp;
                    if e.wv_ptr != 0
                        && e.last_visible
                        && e.last_rect == qrect
                        && e.last_url == url_str
                    {
                        None
                    } else {
                        Some((
                            hp,
                            e.wv_ptr,
                            e.last_visible,
                            e.last_rect,
                            e.last_url.clone(),
                        ))
                    }
                });
            }
        }
        for ptr in stale_ptrs {
            unsafe { drop_wv(ptr) };
        }
        if let Some((wv, fb)) = hide_target {
            unsafe {
                let host = wv.window().or(fb);
                eval_js(&wv, PAUSE_MEDIA_JS);
                restore_host_first_responder_if_needed(host.as_deref(), Some(&wv));
                wv.setHidden(true);
            }
            return;
        }
        let Some((host_ptr, existing_wv_ptr, prev_visible, prev_rect, prev_url)) = show_plan else {
            return;
        };
        let (wv, owned_ptr, created_new) = unsafe {
            let Some(cv) = (&*(host_ptr as *const NSWindow)).contentView() else {
                return;
            };
            let cy = if cv.isFlipped() {
                y as f64
            } else {
                (cv.bounds().size.height - (y as f64 + h as f64)).max(0.0)
            };
            let frame = NSRect::new(NSPoint::new(x as f64, cy), NSSize::new(w as f64, h as f64));
            let (wv, owned_ptr, created_new) = ensure_webview(mtm, existing_wv_ptr, &cv, frame);
            if prev_rect != qrect || !prev_visible {
                without_ca_actions(|| {
                    if prev_rect != qrect {
                        wv.setFrame(frame);
                    }
                    if !prev_visible {
                        wv.setHidden(false);
                    }
                });
            }
            if prev_url != url_str {
                if let Some(nu) = NSURL::URLWithString(&ns(url_str)) {
                    if url_str.starts_with("file://") {
                        if let Some(rt) = NSURL::URLWithString(&ns("file:///")) {
                            let _ = wv.loadFileURL_allowingReadAccessToURL(&nu, &rt);
                        }
                    } else {
                        let _ = wv.loadRequest(&NSURLRequest::requestWithURL(&nu));
                    }
                }
            }
            (wv, owned_ptr, created_new)
        };
        let mut discard_ptr = 0usize;
        {
            let mut map = lock_cell(&OVERLAYS);
            if let Some(e) = map.get_mut(&window_key) {
                if created_new && e.wv_ptr != 0 {
                    discard_ptr = owned_ptr;
                } else {
                    e.wv_ptr = owned_ptr;
                    e.last_rect = qrect;
                    e.last_visible = true;
                    e.last_url = url_str.to_string();
                }
            } else if created_new {
                discard_ptr = owned_ptr;
            }
        }
        drop(wv);
        if discard_ptr != 0 {
            unsafe { drop_wv(discard_ptr) };
        }
    }

    /// Temporarily hide the native `WKWebView` during a short split-view transition without
    /// pausing media playback, preventing async `CAMetalLayer` vs. AppKit seam tearing.
    pub fn suspend_preview_webview_for_transition(window_key: u64) {
        if crate::is_remote_worker_mode() {
            return;
        }
        let Some(_mtm) = MainThreadMarker::new() else {
            return;
        };
        let target = {
            let mut map = lock_cell(&OVERLAYS);
            map.get_mut(&window_key).and_then(|e| {
                if e.wv_ptr != 0 && e.last_visible {
                    e.last_visible = false;
                    let wv = unsafe { Retained::retain(e.wv_ptr as *mut WKWebView) };
                    let fb = (e.host_ptr != 0)
                        .then(|| unsafe { Retained::retain(e.host_ptr as *mut NSWindow) })
                        .flatten();
                    wv.map(|v| (v, fb))
                } else {
                    None
                }
            })
        };
        if let Some((wv, fb)) = target {
            unsafe {
                let host = wv.window().or(fb);
                restore_host_first_responder_if_needed(host.as_deref(), Some(&wv));
                without_ca_actions(|| {
                    wv.setHidden(true);
                });
            }
        }
    }

    pub fn reload_preview_webview_for_window(window_key: u64) {
        if crate::is_remote_worker_mode() {
            return;
        }
        let Some(_mtm) = MainThreadMarker::new() else {
            return;
        };
        let wv = {
            let map = lock_cell(&OVERLAYS);
            map.get(&window_key)
                .filter(|e| e.wv_ptr != 0 && e.last_visible)
                .and_then(|e| unsafe { Retained::retain(e.wv_ptr as *mut WKWebView) })
        };
        if let Some(wv) = wv {
            let _ = unsafe { wv.reload() };
        }
    }

    pub fn destroy_preview_webview_for_window(window_key: u64) {
        if crate::is_remote_worker_mode() {
            return;
        }
        let Some(_mtm) = MainThreadMarker::new() else {
            return;
        };
        let removed = lock_cell(&OVERLAYS).remove(&window_key);
        if let Some(e) = removed {
            unsafe { deactivate_webview(e.wv_ptr, None, true) };
        }
    }

    pub fn sync_preview_webview_theme(window_key: u64, is_dark: bool, bg_hex: &str, fg_hex: &str) {
        if crate::is_remote_worker_mode() {
            return;
        }
        let Some(_mtm) = MainThreadMarker::new() else {
            return;
        };
        let sch = if is_dark { "dark" } else { "light" };
        let bg = sanitize_theme_hex(bg_hex, if is_dark { "#12151e" } else { "#f7f8fb" });
        let fg = sanitize_theme_hex(fg_hex, if is_dark { "#e6ecf8" } else { "#1a1f2e" });
        let js = format!("(function(){{try{{document.documentElement.style.colorScheme='{sch}';document.documentElement.style.setProperty('--snaildock-bg','{bg}');document.documentElement.style.setProperty('--snaildock-fg','{fg}');}}catch(e){{}}}})();");
        let wv = {
            let mut m = lock_cell(&OVERLAYS);
            m.get_mut(&window_key)
                .filter(|e| e.wv_ptr != 0 && e.last_dark != Some(is_dark))
                .and_then(|e| {
                    e.last_dark = Some(is_dark);
                    unsafe { Retained::retain(e.wv_ptr as *mut WKWebView) }
                })
        };
        if let Some(wv) = wv {
            unsafe { eval_js(&wv, &js) };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    macro_rules! noop {
        ($($name:ident($($t:ty),*)),*) => { $(pub fn $name($(_: $t),*) {})* };
    }
    noop!(
        sync_preview_webview_for_window(u64, bool, f32, f32, f32, f32, Option<&str>),
        suspend_preview_webview_for_transition(u64),
        reload_preview_webview_for_window(u64),
        destroy_preview_webview_for_window(u64),
        sync_preview_webview_theme(u64, bool, &str, &str)
    );
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_show_webview_and_nil_responder_safety() {
        let (u, u2) = (
            Some("http://127.0.0.1:8080"),
            Some("http://127.0.0.1:8080/a.html"),
        );
        for (vis, w, h, url, exp) in [
            (false, 400.0, 300.0, u, false),
            (true, 20.0, 300.0, u, false),
            (true, 400.0, 300.0, None, false),
            (true, 400.0, 300.0, Some("   "), false),
            (true, 400.0, 300.0, u2, true),
        ] {
            assert_eq!(should_show_webview(vis, w, h, url), exp);
        }
        assert_eq!(sanitize_theme_hex("#1a2b3c", "#000000"), "#1a2b3c");
        assert_eq!(sanitize_theme_hex("';alert(1);//", "#12151e"), "#12151e");
        #[cfg(target_os = "macos")]
        unsafe {
            imp::restore_host_first_responder_if_needed(None, None);
            assert!(imp::find_gpui_responder_view(None, std::ptr::null()).is_none());
        }
    }
}
