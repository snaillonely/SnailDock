use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicU8,
    Ordering::{AcqRel, Acquire, Release},
};
use std::sync::{Mutex, MutexGuard, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{define_class, msg_send, sel, AnyThread, ClassType, MainThreadMarker};
use objc2_app_kit::{
    NSAnimatablePropertyContainer, NSAnimationContext, NSApplication,
    NSApplicationActivationOptions as ActOpt, NSBackingStoreType, NSBitmapImageFileType,
    NSBitmapImageRep, NSColor, NSHapticFeedbackManager, NSHapticFeedbackPattern,
    NSHapticFeedbackPerformanceTime, NSHapticFeedbackPerformer, NSImage, NSPasteboard,
    NSRunningApplication, NSScreen, NSWindow, NSWindowAnimationBehavior as Anim,
    NSWindowCollectionBehavior as Coll, NSWindowOcclusionState, NSWindowStyleMask as Mask,
    NSWorkspace,
};
use objc2_foundation::{
    NSBundle, NSData, NSDictionary, NSDistributedNotificationCenter, NSFileManager, NSNotification,
    NSNotificationCenter, NSNumber, NSPoint, NSRect, NSSize, NSString, NSTimer, NSUserDefaults,
    NSURL,
};
use snaildock_domain::WindowRelaunchRecord;

use crate::{
    compute_next_display_rect, display_local_visible_rect, is_split_view_tiled_fullscreen,
    lock_cell, DisplayInfo, KeyWindowDisplaySnapshot, LiveMacosWindowGeometry,
    MacOsPermissionsReport, AGENT_ICON_AGY_SVG, AGENT_ICON_CLAUDE_SVG, AGENT_ICON_CODEBUDDY_SVG,
    AGENT_ICON_CODEX_SVG, AGENT_ICON_GROK_SVG,
};

#[repr(C)]
struct RawCFUUIDBytes {
    bytes: [u8; 16],
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSApp: *mut AnyObject;
}
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUUIDGetUUIDBytes(uuid: *const c_void) -> RawCFUUIDBytes;
    fn CFRelease(cf: *const c_void);
}

#[derive(Default)]
struct AppKitState {
    key_display: Option<KeyWindowDisplaySnapshot>,
    ptr_displays: HashMap<usize, KeyWindowDisplaySnapshot>,
    ptr_visible: HashMap<usize, bool>,
    uid_to_ptr: HashMap<u64, usize>,
    hidden_fs: HashSet<usize>,
    transitioning_fs: HashSet<usize>,
    failed_fs: HashSet<usize>,
    deferred_bg_fs: HashSet<usize>,
    relay_cover_win_ptr: usize,
    relay_cover_timer_ptr: usize,
}

static CACHED_DARK_MODE: AtomicU8 = AtomicU8::new(0);
static MACOS_DISPLAY_ENV_EPOCH: AtomicU64 = AtomicU64::new(1);
static MACOS_OCCLUSION_EPOCH: AtomicU64 = AtomicU64::new(1);
static ANY_APP_WINDOW_VISIBLE: AtomicBool = AtomicBool::new(true);
static STATE: OnceLock<Mutex<AppKitState>> = OnceLock::new();

fn state() -> MutexGuard<'static, AppKitState> {
    lock_cell(&STATE)
}
pub(crate) fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}
pub(crate) fn win_ptr(w: &NSWindow) -> usize {
    (w as *const NSWindow) as usize
}
fn is_nsapp_initialized() -> bool {
    unsafe { !NSApp.is_null() }
}
fn on_mt<T: Default>(f: impl FnOnce(MainThreadMarker) -> T) -> T {
    MainThreadMarker::new().map_or_else(T::default, f)
}
fn try_app(mtm: MainThreadMarker) -> Option<Retained<NSApplication>> {
    // CRITICAL: Never call `NSApplication::sharedApplication` before GPUI initializes
    // `[GPUIApplication sharedApplication]`, otherwise Cocoa permanently instantiates a plain
    // `NSApplication` lacking GPUI's `platform` ivar!
    is_nsapp_initialized().then(|| NSApplication::sharedApplication(mtm))
}

pub(crate) fn for_each_window(mtm: MainThreadMarker, mut f: impl FnMut(&NSWindow)) {
    let Some(a) = try_app(mtm) else {
        return;
    };
    let wins = a.windows();
    for i in 0..wins.count() {
        f(&wins.objectAtIndex(i));
    }
}

pub(crate) fn lookup_bound_nswindow_ptr(uid: u64) -> Option<usize> {
    state().uid_to_ptr.get(&uid).copied()
}

fn activate_app_now(a: &NSApplication) {
    #[allow(deprecated)]
    a.activateIgnoringOtherApps(true);
    #[allow(deprecated)]
    let opts = ActOpt::ActivateAllWindows | ActOpt::ActivateIgnoringOtherApps;
    let _ = NSRunningApplication::currentApplication().activateWithOptions(opts);
}

fn ensure_fullscreen_primary(w: &NSWindow) {
    let b = w.collectionBehavior();
    if !b.intersects(Coll::FullScreenPrimary | Coll::FullScreenAuxiliary) {
        w.setCollectionBehavior(b | Coll::FullScreenPrimary);
    }
}

fn reveal_window_smooth(w: &NSWindow, secs: f64) {
    w.setAnimationBehavior(Anim::Default);
    if secs > 0.0 {
        NSAnimationContext::beginGrouping();
        NSAnimationContext::currentContext().setDuration(secs);
        w.animator().setAlphaValue(1.0);
        NSAnimationContext::endGrouping();
    } else {
        w.setAlphaValue(1.0);
    }
}

fn screen_display_id(s: &NSScreen) -> Option<u32> {
    let obj = s.deviceDescription().objectForKey(&ns("NSScreenNumber"))?;
    let id = obj.downcast_ref::<NSNumber>()?.unsignedIntValue();
    (id != 0).then_some(id)
}

fn screen_display_key(s: &NSScreen, idx: usize) -> String {
    screen_display_id(s).map_or_else(
        || {
            let sz = s.frame().size;
            format!(
                "screen-{idx}-{}x{}",
                sz.width.round() as i32,
                sz.height.round() as i32
            )
        },
        |id| format!("cgdisplay-{id}"),
    )
}

pub fn macos_display_uuid_for_cg_id(display_id: u32) -> Option<String> {
    if display_id == 0 {
        return None;
    }
    let cf = unsafe { CGDisplayCreateUUIDFromDisplayID(display_id) };
    if cf.is_null() {
        return None;
    }
    let b = unsafe {
        let x = CFUUIDGetUUIDBytes(cf).bytes;
        CFRelease(cf);
        x
    };
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

fn screen_display_uuid(s: &NSScreen) -> Option<String> {
    macos_display_uuid_for_cg_id(screen_display_id(s)?)
}

fn screen_to_display_info(s: &NSScreen, index: usize, is_main: bool) -> DisplayInfo {
    let (f, v) = (s.frame(), s.visibleFrame());
    DisplayInfo {
        display_key: screen_display_key(s, index),
        index,
        is_main,
        x: f.origin.x,
        y: f.origin.y,
        width: f.size.width,
        height: f.size.height,
        visible_x: v.origin.x,
        visible_y: v.origin.y,
        visible_width: v.size.width,
        visible_height: v.size.height,
    }
}

fn snapshot_for_nsscreen(s: Option<&NSScreen>) -> KeyWindowDisplaySnapshot {
    s.map_or_else(Default::default, |s| {
        let sz = s.frame().size;
        KeyWindowDisplaySnapshot {
            display_key: Some(screen_display_key(s, 0)),
            display_uuid: screen_display_uuid(s),
            screen_width: sz.width as f32,
            screen_height: sz.height as f32,
        }
    })
}

fn notif_ptr(n: &NSNotification) -> Option<usize> {
    n.object().map(|o| (&*o as *const AnyObject) as usize)
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SnailDockAppObserver"]
    struct AppObserver;

    impl AppObserver {
        #[unsafe(method(onThemeChanged:))]
        fn on_theme_changed(&self, _: &NSNotification) {
            refresh_cached_dark_mode();
            MACOS_DISPLAY_ENV_EPOCH.fetch_add(1, AcqRel);
        }
        #[unsafe(method(onDisplayOrKeyChanged:))]
        fn on_display_or_key_changed(&self, _: &NSNotification) {
            on_mt(|m| { refresh_cached_key_display(m); refresh_cached_window_occlusion(m); });
        }
        #[unsafe(method(onOcclusionChanged:))]
        fn on_occlusion_changed(&self, _: &NSNotification) { on_mt(refresh_cached_window_occlusion); }
        #[unsafe(method(onWillEnterFullScreen:))]
        fn on_will_enter_fullscreen(&self, n: &NSNotification) {
            if let Some(p) = notif_ptr(n) {
                let mut st = state();
                st.failed_fs.remove(&p);
                st.transitioning_fs.insert(p);
            }
        }
        #[unsafe(method(onDidEnterFullScreen:))]
        fn on_did_enter_fullscreen(&self, n: &NSNotification) {
            dismiss_fullscreen_relay_cover_on_mt();
            let Some(o) = n.object() else { return };
            let ptr = (&*o as *const AnyObject) as usize;
            let was = {
                let mut st = state();
                st.transitioning_fs.remove(&ptr);
                st.failed_fs.remove(&ptr);
                st.deferred_bg_fs.remove(&ptr);
                st.hidden_fs.remove(&ptr)
            };
            if was {
                if let (Some(mtm), Some(win)) = (MainThreadMarker::new(), o.downcast_ref::<NSWindow>()) {
                    if macos_is_frontmost_this_app_bundle() {
                        if let Some(a) = try_app(mtm) {
                            activate_app_now(&a);
                        }
                        win.makeKeyAndOrderFront(None);
                    }
                    reveal_window_smooth(win, 0.14);
                }
            }
        }
        #[unsafe(method(onDidFailToEnterFullScreen:))]
        fn on_did_fail_enter_fullscreen(&self, n: &NSNotification) {
            dismiss_fullscreen_relay_cover_on_mt();
            if let Some(p) = notif_ptr(n) {
                let mut st = state();
                st.transitioning_fs.remove(&p);
                st.failed_fs.insert(p);
            }
        }
        #[unsafe(method(onRelayCoverFailsafeTick:))]
        fn on_relay_cover_failsafe_tick(&self, _: &NSTimer) {
            dismiss_fullscreen_relay_cover_on_mt();
        }
        #[unsafe(method(onExitFullScreen:))]
        fn on_exit_fullscreen(&self, n: &NSNotification) {
            if let Some(p) = notif_ptr(n) {
                let mut st = state();
                st.transitioning_fs.remove(&p);
                st.failed_fs.remove(&p);
                st.hidden_fs.remove(&p);
            }
        }
    }
);

fn refresh_cached_dark_mode() {
    let dark = NSUserDefaults::standardUserDefaults()
        .stringForKey(&ns("AppleInterfaceStyle"))
        .is_some_and(|s| s.to_string().eq_ignore_ascii_case("Dark"));
    CACHED_DARK_MODE.store(if dark { 2 } else { 1 }, Release);
}

fn refresh_cached_key_display(mtm: MainThreadMarker) {
    let Some(a) = try_app(mtm) else {
        return;
    };
    let fb = NSScreen::mainScreen(mtm).or_else(|| {
        let s = NSScreen::screens(mtm);
        (s.count() > 0).then(|| s.objectAtIndex(0))
    });
    let mut per_win = HashMap::new();
    for_each_window(mtm, |w| {
        per_win.insert(
            win_ptr(w),
            snapshot_for_nsscreen(w.screen().or_else(|| fb.clone()).as_deref()),
        );
    });
    let act = a.keyWindow().or_else(|| a.mainWindow());
    let snap = act
        .as_deref()
        .and_then(|w| per_win.get(&win_ptr(w)).cloned())
        .unwrap_or_else(|| snapshot_for_nsscreen(act.and_then(|w| w.screen()).or(fb).as_deref()));
    let mut st = state();
    (st.ptr_displays, st.key_display) = (per_win, Some(snap));
    MACOS_DISPLAY_ENV_EPOCH.fetch_add(1, AcqRel);
}

fn refresh_cached_window_occlusion(mtm: MainThreadMarker) {
    let Some(a) = try_app(mtm) else {
        return;
    };
    let hidden = a.isHidden();
    let (mut per_win, mut normal, mut any_vis) = (HashMap::new(), 0usize, false);
    for_each_window(mtm, |w| {
        let (vis, mini) = (w.isVisible(), w.isMiniaturized());
        if !vis && !mini {
            return;
        }
        if w.level() == 0 {
            normal += 1;
        }
        let ok =
            !hidden && vis && !mini && w.occlusionState().contains(NSWindowOcclusionState::Visible);
        per_win.insert(win_ptr(w), ok);
        any_vis |= ok;
    });
    let eff = !hidden && (any_vis || (normal == 0 && per_win.is_empty()));
    state().ptr_visible = per_win;
    ANY_APP_WINDOW_VISIBLE.store(eff, Release);
    MACOS_OCCLUSION_EPOCH.fetch_add(1, AcqRel);
}

fn ensure_observers_registered() {
    if CACHED_DARK_MODE.load(Acquire) == 0 {
        refresh_cached_dark_mode();
    }
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    static REG: OnceLock<usize> = OnceLock::new();
    let _ = REG.get_or_init(|| unsafe {
        let obs: Retained<AppObserver> = msg_send![AppObserver::alloc(), init];
        let th = ns("AppleInterfaceThemeChangedNotification");
        NSDistributedNotificationCenter::defaultCenter()
            .addObserver_selector_name_object(&obs, sel!(onThemeChanged:), Some(&th), None);
        let nc = NSNotificationCenter::defaultCenter();
        for (s, names) in [
            (sel!(onDisplayOrKeyChanged:), "NSWindowDidChangeScreenNotification NSWindowDidBecomeKeyNotification NSWindowDidBecomeMainNotification NSApplicationDidChangeScreenParametersNotification"),
            (sel!(onOcclusionChanged:), "NSWindowDidChangeOcclusionStateNotification NSWindowDidMiniaturizeNotification NSWindowDidDeminiaturizeNotification NSWindowWillCloseNotification NSApplicationDidHideNotification NSApplicationDidUnhideNotification"),
            (sel!(onWillEnterFullScreen:), "NSWindowWillEnterFullScreenNotification"),
            (sel!(onDidEnterFullScreen:), "NSWindowDidEnterFullScreenNotification"),
            (sel!(onDidFailToEnterFullScreen:), "NSWindowDidFailToEnterFullScreenNotification"),
            (sel!(onExitFullScreen:), "NSWindowWillExitFullScreenNotification NSWindowDidExitFullScreenNotification"),
        ] {
            for n in names.split(' ') {
                nc.addObserver_selector_name_object(&obs, s, Some(&ns(n)), None);
            }
        }
        refresh_cached_dark_mode();
        refresh_cached_key_display(mtm);
        refresh_cached_window_occlusion(mtm);
        Retained::into_raw(obs) as usize
    });
}

fn try_general_pasteboard() -> Option<Retained<NSPasteboard>> {
    unsafe { msg_send![NSPasteboard::class(), generalPasteboard] }
}

fn read_pasteboard_plain_text(pb: &NSPasteboard) -> Option<String> {
    for ty in ["public.utf8-plain-text", "NSStringPboardType"] {
        if let Some(s) = pb.stringForType(&ns(ty)) {
            let txt = s.to_string();
            if !txt.is_empty() {
                return Some(txt);
            }
        }
    }
    None
}

fn write_pasteboard_plain_text(pb: &NSPasteboard, text: &str) -> bool {
    pb.clearContents();
    pb.setString_forType(&ns(text), &ns("public.utf8-plain-text"))
}

/// Read UTF-8 plain text directly from macOS `NSPasteboard::generalPasteboard()`.
///
/// Returns `Some(Some(text))` when the system pasteboard contains non-empty plain text,
/// `Some(None)` when the system pasteboard is accessible but currently holds no plain text
/// (e.g. empty or image-only), or `None` when the pasteboard service is unreachable (e.g.
/// restricted sandbox or non-macOS). `NSPasteboard` talks directly to `pbs` over XPC without
/// initializing `NSApplication` or connecting to WindowServer, so Tier 2 UI Workers can read
/// external-app clipboard contents synchronously without acquiring a Dock icon.
pub fn try_read_system_clipboard_text() -> Option<Option<String>> {
    let pb = try_general_pasteboard()?;
    Some(read_pasteboard_plain_text(&pb))
}

/// Write UTF-8 plain text directly to macOS `NSPasteboard::generalPasteboard()`.
pub fn write_system_clipboard_text(text: &str) -> bool {
    let Some(pb) = try_general_pasteboard() else {
        return false;
    };
    write_pasteboard_plain_text(&pb, text)
}

pub fn stage_clipboard_image_to_temp() -> Option<PathBuf> {
    let _mtm = MainThreadMarker::new()?;
    let pb = try_general_pasteboard()?;
    if read_pasteboard_plain_text(&pb).is_some() {
        return None;
    }
    let png = pb.dataForType(&ns("public.png")).or_else(|| {
        let tiff = pb.dataForType(&ns("public.tiff"))?;
        let rep = NSBitmapImageRep::imageRepWithData(&tiff)?;
        unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
        }
    })?;
    let bytes = png.to_vec();
    if bytes.is_empty() {
        return None;
    }
    let _ = std::fs::create_dir_all("/tmp/snaildock-drops");
    static DROP_SEQ: AtomicU64 = AtomicU64::new(1);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let pid = std::process::id();
    let seq = DROP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dst = PathBuf::from(format!(
        "/tmp/snaildock-drops/clipboard-{pid}-{ts}-{seq}.png"
    ));
    std::fs::write(&dst, &bytes).ok()?;
    Some(dst)
}

pub fn probe_macos_permissions_detailed() -> MacOsPermissionsReport {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    let app_bundle =
        std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS"));
    let fda = [
        "Library/Application Support/com.apple.TCC/TCC.db",
        "Library/Safari/Bookmarks.plist",
    ]
    .iter()
    .any(|r| std::fs::File::open(home.join(r)).is_ok())
        || std::fs::read_dir(home.join("Library/Mail")).is_ok();
    MacOsPermissionsReport {
        accessibility_trusted: unsafe { AXIsProcessTrusted() },
        screen_recording_granted: unsafe { CGPreflightScreenCaptureAccess() },
        full_disk_access: fda,
        notifications_available: (app_bundle
            && NSBundle::mainBundle().bundleIdentifier().is_some())
            || Path::new("/usr/bin/osascript").exists(),
        running_as_app_bundle: app_bundle,
    }
}

pub fn macos_prefers_reduced_motion() -> bool {
    if crate::is_remote_worker_mode() {
        return false;
    }
    MainThreadMarker::new()
        .is_some_and(|_| NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion())
}

pub fn macos_is_frontmost_this_app_bundle() -> bool {
    if crate::is_remote_worker_mode() {
        return true;
    }
    let Some(_mtm) = MainThreadMarker::new() else {
        return true;
    };
    let Some(f) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
        return true;
    };
    let c = NSRunningApplication::currentApplication();
    c.processIdentifier() == f.processIdentifier()
        || match (c.bundleIdentifier(), f.bundleIdentifier()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

pub fn perform_haptic_feedback() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };
    NSHapticFeedbackManager::defaultPerformer().performFeedbackPattern_performanceTime(
        NSHapticFeedbackPattern::Alignment,
        NSHapticFeedbackPerformanceTime::Default,
    );
}

pub fn trash_item_at_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("目标文件或目录不存在".into());
    }
    let url = NSURL::fileURLWithPath(&ns(&path.to_string_lossy()));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|_| "移至废纸篓失败（请检查文件权限或是否被占用）".into())
}

pub fn bring_all_windows_to_front() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    on_mt(|m| {
        let Some(a) = try_app(m) else {
            return;
        };
        #[allow(deprecated)]
        a.activateIgnoringOtherApps(true);
        a.arrangeInFront(None);
    });
}

pub(crate) fn nsimage_from_png_bytes(png: &[u8], pt: f64) -> Option<Retained<NSImage>> {
    let img = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png))?;
    img.setSize(NSSize::new(pt, pt));
    Some(img)
}

pub(crate) fn rasterize_svg_to_nsimage(
    raw_svg: &str,
    hex_color: Option<&str>,
    px: u32,
    pt: f64,
) -> Option<Retained<NSImage>> {
    let tinted = hex_color.map_or_else(
        || raw_svg.to_string(),
        |hex| {
            let mut s = raw_svg.to_string();
            for p in ["currentColor", "#FFFFFF", "#ffffff", "#000000"] {
                s = s.replace(p, hex);
            }
            s.replace("fill=\"white\"", &format!("fill=\"{hex}\""))
                .replace("fill=\"black\"", &format!("fill=\"{hex}\""))
        },
    );
    let tree = resvg::usvg::Tree::from_str(&tinted, &resvg::usvg::Options::default()).ok()?;
    let (mut pm, sz) = (resvg::tiny_skia::Pixmap::new(px, px)?, tree.size());
    let sc = (px as f32 / sz.width().max(1.0)).min(px as f32 / sz.height().max(1.0)) * 0.88;
    let ts = resvg::tiny_skia::Transform::from_scale(sc, sc).post_translate(
        (px as f32 - sz.width() * sc) * 0.5,
        (px as f32 - sz.height() * sc) * 0.5,
    );
    resvg::render(&tree, ts, &mut pm.as_mut());
    nsimage_from_png_bytes(&pm.encode_png().ok()?, pt)
}

pub fn apply_macos_native_menu_polish() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let Some(menu) = MainThreadMarker::new()
        .and_then(try_app)
        .and_then(|a| a.mainMenu())
    else {
        return;
    };
    let count = menu.numberOfItems();
    if count <= 0 {
        return;
    }
    if let Some(it) = menu.itemAtIndex(0) {
        let t = ns("SnailDock");
        it.setTitle(&t);
        if let Some(sub) = it.submenu() {
            sub.setTitle(&t);
        }
    }
    static IMGS: OnceLock<[usize; 5]> = OnceLock::new();
    let imgs = IMGS.get_or_init(|| {
        let r = rasterize_svg_to_nsimage;
        [
            r(AGENT_ICON_AGY_SVG, Some("#58A6FF"), 32, 16.0),
            r(AGENT_ICON_CODEX_SVG, Some("#E5E9F0"), 32, 16.0),
            r(AGENT_ICON_CLAUDE_SVG, None, 32, 16.0),
            r(AGENT_ICON_CODEBUDDY_SVG, Some("#00A870"), 32, 16.0),
            r(AGENT_ICON_GROK_SVG, Some("#E5E9F0"), 32, 16.0),
        ]
        .map(|o| {
            o.map_or(0, |img| {
                img.setTemplate(false);
                Retained::into_raw(img) as usize
            })
        })
    });
    for i in 0..count {
        let Some(bar) = menu.itemAtIndex(i) else {
            continue;
        };
        let Some(sub) = bar.submenu() else { continue };
        if bar.title().to_string() != "Agents" && sub.title().to_string() != "Agents" {
            continue;
        }
        let n = sub.numberOfItems();
        for (idx, &ptr) in imgs
            .iter()
            .enumerate()
            .filter(|&(i, &p)| (i as isize) < n && p != 0)
        {
            if let Some(mi) = sub.itemAtIndex(idx as isize) {
                mi.setImage(Some(unsafe { &*(ptr as *const NSImage) }));
                unsafe {
                    if msg_send![&*mi, respondsToSelector: sel!(setPreferredImageVisibility:)] {
                        let _: () = msg_send![&*mi, setPreferredImageVisibility: 1isize];
                    }
                }
            }
        }
        break;
    }
}

pub fn macos_display_local_visible_rect_for_uuid(
    target_uuid: Option<&str>,
) -> Option<(f64, f64, f64, f64)> {
    if crate::is_remote_worker_mode() {
        return None;
    }
    let screens = NSScreen::screens(MainThreadMarker::new()?);
    let mut fb = None;
    for i in 0..screens.count() {
        let s = screens.objectAtIndex(i);
        let vis = display_local_visible_rect(&screen_to_display_info(&s, i, i == 0));
        if i == 0 {
            fb = Some(vis);
        }
        if target_uuid
            .is_some_and(|w| screen_display_uuid(&s).is_some_and(|u| u.eq_ignore_ascii_case(w)))
        {
            return Some(vis);
        }
    }
    fb
}

pub fn list_macos_displays() -> Vec<DisplayInfo> {
    if crate::is_remote_worker_mode() {
        return Vec::new();
    }
    on_mt(|mtm| {
        let screens = NSScreen::screens(mtm);
        let mp = NSScreen::mainScreen(mtm).map(|s| (&*s as *const NSScreen) as usize);
        (0..screens.count())
            .map(|i| {
                let s = screens.objectAtIndex(i);
                screen_to_display_info(
                    &s,
                    i,
                    i == 0 || mp == Some((&*s as *const NSScreen) as usize),
                )
            })
            .collect()
    })
}

pub fn macos_display_env_epoch() -> u64 {
    ensure_observers_registered();
    MACOS_DISPLAY_ENV_EPOCH.load(Acquire)
}
pub fn macos_occlusion_epoch() -> u64 {
    ensure_observers_registered();
    MACOS_OCCLUSION_EPOCH.load(Acquire)
}
pub fn is_macos_dark_mode() -> bool {
    let c = CACHED_DARK_MODE.load(Acquire);
    if c != 0 {
        return c == 2;
    }
    ensure_observers_registered();
    CACHED_DARK_MODE.load(Acquire) == 2
}

fn cached_display_or_refresh(
    lookup: impl Fn() -> Option<KeyWindowDisplaySnapshot>,
) -> Option<KeyWindowDisplaySnapshot> {
    if crate::is_remote_worker_mode() {
        return None;
    }
    ensure_observers_registered();
    lookup().or_else(|| {
        refresh_cached_key_display(MainThreadMarker::new()?);
        lookup()
    })
}

pub fn cached_key_window_display_snapshot() -> KeyWindowDisplaySnapshot {
    cached_display_or_refresh(|| state().key_display.clone()).unwrap_or_default()
}

pub fn cached_window_display_snapshot(window_uid: u64) -> KeyWindowDisplaySnapshot {
    cached_display_or_refresh(|| {
        let st = state();
        st.ptr_displays
            .get(st.uid_to_ptr.get(&window_uid)?)
            .cloned()
    })
    .unwrap_or_else(cached_key_window_display_snapshot)
}

fn bind_window_ptr(mtm: MainThreadMarker, uid: u64, ptr: usize) {
    {
        let mut st = state();
        st.uid_to_ptr.retain(|&u, &mut p| u == uid || p != ptr);
        st.uid_to_ptr.insert(uid, ptr);
    }
    refresh_cached_key_display(mtm);
    refresh_cached_window_occlusion(mtm);
}

pub fn bind_macos_window_uid_with_size_hint(
    window_uid: u64,
    is_active: bool,
    width_pt: f32,
    height_pt: f32,
) {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    ensure_observers_registered();
    let Some(a) = try_app(mtm) else {
        return;
    };
    let chosen = is_active
        .then(|| a.keyWindow().map(|w| win_ptr(&w)))
        .flatten()
        .or_else(|| {
            let claimed: HashSet<usize> = state()
                .uid_to_ptr
                .iter()
                .filter(|(&u, _)| u != window_uid)
                .map(|(_, &p)| p)
                .collect();
            let wins = a.windows();
            let (mut best, mut pick) = (f32::MAX, None);
            for i in (0..wins.count()).rev() {
                let w = wins.objectAtIndex(i);
                let ptr = win_ptr(&w);
                if claimed.contains(&ptr) || w.level() != 0 {
                    continue;
                }
                let sz = w.frame().size;
                let d = (sz.width as f32 - width_pt).abs() + (sz.height as f32 - height_pt).abs();
                if d < best {
                    (best, pick) = (d, Some(ptr));
                }
            }
            pick
        });
    if let Some(ptr) = chosen {
        bind_window_ptr(mtm, window_uid, ptr);
    }
}

pub fn bind_macos_window_uid_to_key_window(window_uid: u64) {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    on_mt(|mtm| {
        ensure_observers_registered();
        if let Some(w) = try_app(mtm).and_then(|a| a.keyWindow()) {
            bind_window_ptr(mtm, window_uid, win_ptr(&w));
        }
    });
}

pub fn release_macos_window_uid_tracking(window_uid: u64) {
    state().uid_to_ptr.remove(&window_uid);
}

pub fn is_macos_window_occluded(window_uid: u64) -> bool {
    if crate::is_remote_worker_mode() {
        return false;
    }
    ensure_observers_registered();
    if !ANY_APP_WINDOW_VISIBLE.load(Acquire) {
        return true;
    }
    let st = state();
    st.uid_to_ptr
        .get(&window_uid)
        .and_then(|p| st.ptr_visible.get(p).copied())
        .is_some_and(|v| !v)
}

fn find_nswindow_for_uid(
    mtm: MainThreadMarker,
    window_uid: u64,
    visible_only: bool,
) -> Option<Retained<NSWindow>> {
    let wins = try_app(mtm)?.windows();
    let mapped = lookup_bound_nswindow_ptr(window_uid);
    let (mut target, mut sole, mut cnt) = (None, None, 0usize);
    for i in 0..wins.count() {
        let w = wins.objectAtIndex(i);
        if mapped == Some(win_ptr(&w)) {
            target = Some(w);
            break;
        }
        if w.level() == 0 && (!visible_only || w.isVisible()) {
            cnt += 1;
            sole = Some(w);
        }
    }
    target.or_else(|| (cnt == 1).then_some(sole).flatten())
}

pub fn query_live_macos_window_geometry(window_uid: u64) -> Option<LiveMacosWindowGeometry> {
    if crate::is_remote_worker_mode() {
        return None;
    }
    let mtm = MainThreadMarker::new()?;
    let t = find_nswindow_for_uid(mtm, window_uid, true)?;
    let scr = t.screen().or_else(|| {
        NSScreen::mainScreen(mtm).or_else(|| {
            let s = NSScreen::screens(mtm);
            (s.count() > 0).then(|| s.objectAtIndex(0))
        })
    })?;
    let is_fs = t.styleMask().contains(Mask::FullScreen);
    let (wf, sf, vf) = (t.frame(), scr.frame(), scr.visibleFrame());
    let (ww, wh, sw) = (wf.size.width, wf.size.height, sf.size.width);
    Some(LiveMacosWindowGeometry {
        x: (wf.origin.x - sf.origin.x) as f32,
        y: (sf.size.height - (wf.origin.y - sf.origin.y) - wh) as f32,
        width: ww as f32,
        height: wh as f32,
        screen_width: sw,
        is_native_fullscreen: is_fs,
        is_split_view_fullscreen: is_split_view_tiled_fullscreen(is_fs, ww, sw),
        is_maximized: !is_fs
            && (ww - vf.size.width).abs() < 1.5
            && (wh - vf.size.height).abs() < 1.5,
        display_uuid: screen_display_uuid(&scr),
    })
}

pub fn move_key_window_to_next_display() -> Result<String, String> {
    if crate::is_remote_worker_mode() {
        return Err("远程渲染模式下请在主窗口执行跨屏移动".into());
    }
    let a = try_app(MainThreadMarker::new().ok_or("无法获取应用窗口状态")?)
        .ok_or("应用尚未完成初始化")?;
    let win = a
        .keyWindow()
        .or_else(|| a.mainWindow())
        .ok_or("当前没有可移动的活动窗口")?;
    if win.styleMask().contains(Mask::FullScreen) {
        return Err("全屏状态下无法跨屏移动，请先退出全屏".into());
    }
    let ds = list_macos_displays();
    if ds.len() < 2 {
        return Err("未检测到其他屏幕".into());
    }
    let ck = win
        .screen()
        .map(|s| screen_display_key(&s, 0))
        .unwrap_or_else(|| ds[0].display_key.clone());
    let cur = ds.iter().position(|d| d.display_key == ck).unwrap_or(0);
    let next = (cur + 1) % ds.len();
    let (o, s) = (win.frame().origin, win.frame().size);
    let (nx, ny, nw, nh) =
        compute_next_display_rect(o.x, o.y, s.width, s.height, &ds[cur], &ds[next]);
    win.setFrame_display_animate(
        NSRect::new(NSPoint::new(nx, ny), NSSize::new(nw, nh)),
        true,
        true,
    );
    Ok(format!("已移至屏幕 {}/{}", next + 1, ds.len()))
}

// ─── Unified Fullscreen & Overlap Handoff Window Choreographer ──────────────

pub fn macos_prepare_app_for_fullscreen_restore() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    on_mt(|mtm| {
        if let Some(a) = try_app(mtm) {
            activate_app_now(&a);
        }
        for_each_window(mtm, |w| {
            if w.isVisible() && w.level() == 0 && !w.styleMask().contains(Mask::FullScreen) {
                ensure_fullscreen_primary(w);
            }
        });
    });
}

fn prepare_unshown_windows(
    fs_primary: bool,
    alpha: f64,
    track: u8,
    order_fn: impl Fn(&NSWindow),
) -> bool {
    if crate::is_remote_worker_mode() {
        return false;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    if fs_primary {
        ensure_observers_registered();
        if let Some(a) = try_app(mtm) {
            activate_app_now(&a);
        }
    }
    let mut any = false;
    for_each_window(mtm, |w| {
        if w.isVisible()
            || w.isMiniaturized()
            || w.level() != 0
            || w.styleMask().contains(Mask::FullScreen)
        {
            return;
        }
        if fs_primary {
            ensure_fullscreen_primary(w);
        }
        w.setAnimationBehavior(Anim::None);
        w.setAlphaValue(alpha);
        if track == 1 {
            state().hidden_fs.insert(win_ptr(w));
        }
        order_fn(w);
        if track == 0 {
            w.setAnimationBehavior(Anim::Default);
        }
        any = true;
    });
    any
}

fn apply_to_pending(pending: HashSet<usize>, activate: bool, mut f: impl FnMut(&NSWindow)) -> bool {
    if crate::is_remote_worker_mode() {
        return false;
    }
    let (false, Some(mtm)) = (pending.is_empty(), MainThreadMarker::new()) else {
        return false;
    };
    if activate {
        if let Some(a) = try_app(mtm) {
            activate_app_now(&a);
        }
    }
    let mut any = false;
    for_each_window(mtm, |w| {
        if pending.contains(&win_ptr(w)) {
            f(w);
            any = true;
        }
    });
    any
}

pub fn macos_begin_hidden_fullscreen_launch() -> bool {
    prepare_unshown_windows(true, 0.0, 1, |w| w.makeKeyAndOrderFront(None))
}
pub fn macos_is_fullscreen_transition_in_progress() -> bool {
    !state().transitioning_fs.is_empty()
}
pub fn macos_is_window_fullscreen_transition_in_progress(window_uid: u64) -> bool {
    let st = state();
    st.uid_to_ptr.get(&window_uid).map_or_else(
        || !st.transitioning_fs.is_empty(),
        |p| st.transitioning_fs.contains(p),
    )
}
pub fn macos_take_window_fullscreen_failed(window_uid: u64) -> bool {
    let mut st = state();
    match st.uid_to_ptr.get(&window_uid).copied() {
        Some(ptr) => st.failed_fs.remove(&ptr),
        None => {
            let had = !st.failed_fs.is_empty();
            st.failed_fs.clear();
            had
        }
    }
}
/// Idempotently request native macOS fullscreen for a specific window.
/// Returns: `0` = not found, `1` = already fullscreen, `2` = transition already in progress,
/// `3` = dispatched `toggleFullScreen:`. Never double-toggles out of fullscreen.
pub fn macos_request_window_enter_fullscreen(window_uid: u64, activate_app: bool) -> u8 {
    if crate::is_remote_worker_mode() {
        return 0;
    }
    on_mt(|mtm| {
        ensure_observers_registered();
        let Some(w) = find_nswindow_for_uid(mtm, window_uid, false) else {
            return 0;
        };
        let ptr = win_ptr(&w);
        if w.styleMask().contains(Mask::FullScreen) {
            return 1;
        }
        {
            let mut st = state();
            if st.transitioning_fs.contains(&ptr) {
                return 2;
            }
            st.failed_fs.remove(&ptr);
        }
        if w.isMiniaturized() {
            w.deminiaturize(None);
        }
        ensure_fullscreen_primary(&w);
        if activate_app {
            if let Some(a) = try_app(mtm) {
                activate_app_now(&a);
            }
            w.makeKeyAndOrderFront(None);
        } else {
            w.orderFrontRegardless();
        }
        w.toggleFullScreen(None);
        3
    })
}
pub fn macos_has_pending_hidden_fullscreen_windows() -> bool {
    !state().hidden_fs.is_empty()
}

pub fn macos_reveal_hidden_fullscreen_windows() {
    macos_reveal_hidden_fullscreen_windows_active(false);
}

pub fn macos_reveal_hidden_fullscreen_windows_active(activate_app: bool) {
    let pending = std::mem::take(&mut state().hidden_fs);
    apply_to_pending(pending, activate_app, |w| {
        if activate_app {
            w.makeKeyAndOrderFront(None);
        }
        reveal_window_smooth(w, 0.14);
    });
}

pub fn macos_reveal_hidden_fullscreen_windows_background() {
    let pending = std::mem::take(&mut state().hidden_fs);
    apply_to_pending(pending, false, |w| {
        w.setAlphaValue(1.0);
        w.orderBack(None);
        w.setAnimationBehavior(Anim::Default);
    });
}

// ─── Unified 2-Process App + Muxd Dual-Window Relay AppKit Helpers ──────────

/// Dispatch a closure asynchronously onto the macOS AppKit main queue via GCD.
pub fn run_on_macos_main_async<F: FnOnce() + Send + 'static>(f: F) {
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

/// Execute a closure synchronously on the macOS AppKit main thread (runs inline if already on main).
pub fn run_on_macos_main_sync_any<R: Send + 'static>(
    f: impl FnOnce() -> R + Send + 'static,
) -> R {
    if MainThreadMarker::new().is_some() {
        return f();
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    run_on_macos_main_async(move || {
        let _ = tx.send(f());
    });
    rx.recv()
        .expect("macOS main thread synchronous dispatch channel closed")
}

/// Return true when this `NSApplication` is currently the active foreground app.
pub fn macos_is_this_app_active() -> bool {
    if crate::is_remote_worker_mode() {
        return true;
    }
    run_on_macos_main_sync_any(|| {
        MainThreadMarker::new()
            .and_then(try_app)
            .is_some_and(|a| a.isActive())
    })
}

fn dismiss_fullscreen_relay_cover_on_mt() {
    let (cover_ptr, timer_ptr) = {
        let mut st = state();
        (
            std::mem::replace(&mut st.relay_cover_win_ptr, 0),
            std::mem::replace(&mut st.relay_cover_timer_ptr, 0),
        )
    };
    unsafe {
        if timer_ptr != 0 {
            if let Some(t) = Retained::from_raw(timer_ptr as *mut NSTimer) {
                t.invalidate();
            }
        }
        if cover_ptr != 0 {
            if let Some(w) = Retained::from_raw(cover_ptr as *mut NSWindow) {
                w.setReleasedWhenClosed(false);
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, begin];
                    let _: () = msg_send![cat, setDisableActions: Bool::YES];
                }
                w.orderOut(None);
                if let Some(cat) = AnyClass::get(c"CATransaction") {
                    let _: () = msg_send![cat, commit];
                    let _: () = msg_send![cat, flush];
                }
            }
        }
    }
}

/// Capture live native GPUI `NSWindow` states on the main thread for 2-phase dual-window relay.
///
/// Returns `(is_app_active, deferral_reason, records)`:
/// - `deferral_reason` is `Some(...)` if any native fullscreen animation is in flight, an AppKit
///   modal panel / attached sheet is open, Split View tiled fullscreen is active, or multiple
///   windows are simultaneously in native fullscreen (`docs/architecture.md`).
pub fn macos_capture_live_app_windows_for_relay() -> (bool, Option<String>, Vec<WindowRelaunchRecord>)
{
    if crate::is_remote_worker_mode() {
        return (false, None, Vec::new());
    }
    run_on_macos_main_sync_any(|| {
        let Some(mtm) = MainThreadMarker::new() else {
            return (false, None, Vec::new());
        };
        let Some(a) = try_app(mtm) else {
            return (false, None, Vec::new());
        };
        ensure_observers_registered();
        let is_active = a.isActive();
        let dark = is_macos_dark_mode();

        let (transitioning, ptr_to_uid, cover_ptr, deferred_bg_fs) = {
            let st = state();
            let rev: HashMap<usize, u64> = st.uid_to_ptr.iter().map(|(&u, &p)| (p, u)).collect();
            (
                !st.transitioning_fs.is_empty(),
                rev,
                st.relay_cover_win_ptr,
                st.deferred_bg_fs.clone(),
            )
        };
        if transitioning {
            return (
                is_active,
                Some("fullscreen_transition_in_progress".into()),
                Vec::new(),
            );
        }
        if a.modalWindow().is_some() {
            return (
                is_active,
                Some("native_modal_window_active".into()),
                Vec::new(),
            );
        }

        let key_ptr = a
            .keyWindow()
            .or_else(|| a.mainWindow())
            .map(|w| win_ptr(&w));
        let screens = NSScreen::screens(mtm);
        let default_screen = NSScreen::mainScreen(mtm)
            .or_else(|| (screens.count() > 0).then(|| screens.objectAtIndex(0)));

        let gpui_win_cls = AnyClass::get(c"GPUIWindow");
        let wins = a.windows();
        let mut records = Vec::new();
        let mut fullscreen_count = 0usize;
        let mut split_view_detected = false;
        let mut sheet_detected = false;
        let mut fallback_uid = 10_000u64;

        for i in 0..wins.count() {
            let w = wins.objectAtIndex(i);
            let ptr = win_ptr(&w);
            if ptr == cover_ptr || w.level() != 0 {
                continue;
            }
            // Ignore private AppKit auxiliary windows (such as `NSToolbarFullScreenWindow` created
            // automatically by macOS in native fullscreen) so only real GPUI windows are relayed.
            if let Some(cls) = gpui_win_cls {
                let is_gpui: Bool = unsafe { msg_send![&*w, isKindOfClass: cls] };
                if !is_gpui.as_bool() {
                    continue;
                }
            } else if !ptr_to_uid.contains_key(&ptr) {
                continue;
            }
            let vis = w.isVisible();
            let mini = w.isMiniaturized();
            let is_deferred_bg_fs = deferred_bg_fs.contains(&ptr);
            if !vis && !mini && !is_deferred_bg_fs {
                continue;
            }
            if w.attachedSheet().is_some() {
                sheet_detected = true;
            }
            let is_fs = w.styleMask().contains(Mask::FullScreen) || is_deferred_bg_fs;
            let scr = w.screen().or_else(|| default_screen.clone());
            let wf = w.frame();
            if is_fs {
                fullscreen_count += 1;
                if let Some(ref s) = scr {
                    if is_split_view_tiled_fullscreen(is_fs, wf.size.width, s.frame().size.width) {
                        split_view_detected = true;
                    }
                }
            }
            let mut disp_idx = 1u32;
            if let Some(ref s) = scr {
                let want_cg = screen_display_id(s);
                for idx in 0..screens.count() {
                    let cand = screens.objectAtIndex(idx);
                    if want_cg.is_some() && screen_display_id(&cand) == want_cg {
                        disp_idx = idx as u32 + 1;
                        break;
                    }
                }
            }
            let uid = ptr_to_uid.get(&ptr).copied().unwrap_or_else(|| {
                fallback_uid += 1;
                fallback_uid
            });
            let title = w.title().to_string();
            let kind = if records.is_empty() {
                "main".to_string()
            } else {
                "secondary".to_string()
            };
            records.push(WindowRelaunchRecord {
                window_id: uid,
                kind,
                title,
                frame: [wf.origin.x, wf.origin.y, wf.size.width, wf.size.height],
                display_id: disp_idx,
                display_uuid: scr.as_deref().and_then(screen_display_uuid),
                was_fullscreen: is_fs,
                was_borderless_fullscreen: false,
                was_minimized: mini,
                is_active: Some(ptr) == key_ptr,
                is_dark_mode: dark,
            });
        }

        let deferral = if sheet_detected {
            Some("native_attached_sheet_active".into())
        } else if split_view_detected {
            Some("split_view_fullscreen_deferred".into())
        } else if fullscreen_count > 1 {
            Some("multi_window_fullscreen_deferred".into())
        } else {
            None
        };

        (is_active, deferral, records)
    })
}

fn find_screen_for_uuid_or_frame(
    mtm: MainThreadMarker,
    want_uuid: Option<&str>,
    frame: [f64; 4],
) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    if let Some(want) = want_uuid.filter(|s| !s.trim().is_empty()) {
        for i in 0..screens.count() {
            let s = screens.objectAtIndex(i);
            if screen_display_uuid(&s).is_some_and(|u| u.eq_ignore_ascii_case(want)) {
                return Some(s);
            }
        }
    }
    let rect = NSRect::new(
        NSPoint::new(frame[0], frame[1]),
        NSSize::new(frame[2], frame[3]),
    );
    for i in 0..screens.count() {
        let s = screens.objectAtIndex(i);
        let sf = s.frame();
        let ix0 = rect.origin.x.max(sf.origin.x);
        let iy0 = rect.origin.y.max(sf.origin.y);
        let ix1 = (rect.origin.x + rect.size.width).min(sf.origin.x + sf.size.width);
        let iy1 = (rect.origin.y + rect.size.height).min(sf.origin.y + sf.size.height);
        if (ix1 - ix0) >= 80.0 && (iy1 - iy0) >= 60.0 {
            return Some(s);
        }
    }
    NSScreen::mainScreen(mtm).or_else(|| (screens.count() > 0).then(|| screens.objectAtIndex(0)))
}

/// Place Standby `App B`'s hidden (`alphaValue == 0.0`, `ignoresMouseEvents == YES`) `NSWindow`s
/// onto the exact target display/frame BEFORE `gpui::force_render_all_macos_windows_synchronously()`.
pub fn macos_apply_standby_window_geometries(
    records: &[WindowRelaunchRecord],
    fullscreen_warmup: bool,
) {
    if crate::is_remote_worker_mode() || records.is_empty() {
        return;
    }
    let recs = records.to_vec();
    run_on_macos_main_sync_any(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        ensure_observers_registered();
        unsafe {
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, begin];
                let _: () = msg_send![cat, setDisableActions: Bool::YES];
            }
        }
        for rec in &recs {
            let Some(win) = find_nswindow_for_uid(mtm, rec.window_id, false) else {
                continue;
            };
            let target_rect = if fullscreen_warmup && rec.was_fullscreen {
                find_screen_for_uuid_or_frame(mtm, rec.display_uuid.as_deref(), rec.frame)
                    .map_or_else(
                        || {
                            NSRect::new(
                                NSPoint::new(rec.frame[0], rec.frame[1]),
                                NSSize::new(rec.frame[2].max(800.0), rec.frame[3].max(600.0)),
                            )
                        },
                        |s| s.frame(),
                    )
            } else {
                NSRect::new(
                    NSPoint::new(rec.frame[0], rec.frame[1]),
                    NSSize::new(rec.frame[2].max(480.0), rec.frame[3].max(360.0)),
                )
            };
            win.setAnimationBehavior(Anim::None);
            win.setAlphaValue(0.0);
            unsafe {
                let _: () = msg_send![&*win, setIgnoresMouseEvents: Bool::YES];
            }
            ensure_fullscreen_primary(&win);
            win.setFrame_display(target_rect, false);
            win.orderBack(None);
        }
        unsafe {
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, commit];
                let _: () = msg_send![cat, flush];
            }
        }
    });
}

/// Show a temporary opaque fullscreen relay cover window on the active fullscreen Space
/// (`MoveToActiveSpace | FullScreenAuxiliary | Stationary | Transient | IgnoresCycle`,
/// `ignoresMouseEvents = YES`, 950ms failsafe timer; NEVER `CanJoinAllSpaces`).
pub fn macos_show_fullscreen_relay_cover(display_uuid: Option<&str>, bg_rgb_hex: u32) {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let uuid_owned = display_uuid.map(str::to_string);
    run_on_macos_main_sync_any(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        ensure_observers_registered();
        dismiss_fullscreen_relay_cover_on_mt();
        let Some(scr) =
            find_screen_for_uuid_or_frame(mtm, uuid_owned.as_deref(), [0.0, 0.0, 1440.0, 900.0])
        else {
            return;
        };
        let frame = scr.frame();
        let cover = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc::<NSWindow>(),
                frame,
                Mask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            );
            // Critical: `NSWindow` defaults to `releasedWhenClosed = YES`; disable it so `Retained`
            // exclusively owns the `+1` retain count without autorelease-pool double-free.
            w.setReleasedWhenClosed(false);
            w
        };
        let r = ((bg_rgb_hex >> 16) & 0xFF) as f64 / 255.0;
        let g = ((bg_rgb_hex >> 8) & 0xFF) as f64 / 255.0;
        let b = (bg_rgb_hex & 0xFF) as f64 / 255.0;
        cover.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            r, g, b, 1.0,
        )));
        cover.setCollectionBehavior(
            Coll::MoveToActiveSpace
                | Coll::FullScreenAuxiliary
                | Coll::Stationary
                | Coll::Transient
                | Coll::IgnoresCycle,
        );
        cover.setAnimationBehavior(Anim::None);
        unsafe {
            let _: () = msg_send![&*cover, setLevel: 25isize];
            let _: () = msg_send![&*cover, setIgnoresMouseEvents: Bool::YES];
            let _: () = msg_send![&*cover, setOpaque: Bool::YES];
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, begin];
                let _: () = msg_send![cat, setDisableActions: Bool::YES];
            }
            cover.setFrame_display(frame, true);
            cover.orderFrontRegardless();
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, commit];
                let _: () = msg_send![cat, flush];
            }
        }
        static COVER_OBS: OnceLock<usize> = OnceLock::new();
        let obs_ptr = *COVER_OBS.get_or_init(|| unsafe {
            let o: Retained<AppObserver> = msg_send![AppObserver::alloc(), init];
            Retained::into_raw(o) as usize
        });
        let obs_ref: &AppObserver = unsafe { &*(obs_ptr as *const AppObserver) };
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                0.95,
                obs_ref,
                sel!(onRelayCoverFailsafeTick:),
                None,
                false,
            )
        };
        let mut st = state();
        st.relay_cover_win_ptr = Retained::into_raw(cover) as usize;
        st.relay_cover_timer_ptr = Retained::into_raw(timer) as usize;
    });
}

/// Immediately dismiss any active fullscreen relay cover window.
pub fn macos_dismiss_fullscreen_relay_cover() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    run_on_macos_main_sync_any(dismiss_fullscreen_relay_cover_on_mt);
}

/// Reveal Standby `App B`'s pre-painted `NSWindow`s at Phase 2 visual cutover inside an atomic
/// zero-animation `CATransaction`:
/// - Flips `ignoresMouseEvents = NO` and `alphaValue = 1.0`.
/// - Preserves exact z-order, keeping minimized windows unexpanded and background fullscreen
///   windows hidden (`orderOut`) until user activation.
/// - Focuses ONLY the originally active window when `activate_focused && !silent_background`.
/// - Dispatches a single native `toggleFullScreen:` when `enter_fullscreen` is true.
pub fn macos_reveal_standby_windows_for_cutover(
    records: &[WindowRelaunchRecord],
    activate_focused: bool,
    silent_background: bool,
    enter_fullscreen: bool,
) {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    let recs = records.to_vec();
    run_on_macos_main_sync_any(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(a) = try_app(mtm) else {
            return;
        };
        ensure_observers_registered();
        unsafe {
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, begin];
                let _: () = msg_send![cat, setDisableActions: Bool::YES];
            }
        }

        let mut focused_win: Option<Retained<NSWindow>> = None;
        let mut fs_win: Option<Retained<NSWindow>> = None;

        if recs.is_empty() {
            for_each_window(mtm, |w| {
                if w.level() != 0 {
                    return;
                }
                unsafe {
                    let _: () = msg_send![w, setIgnoresMouseEvents: Bool::NO];
                }
                w.setAlphaValue(1.0);
                if silent_background {
                    w.orderBack(None);
                } else {
                    w.makeKeyAndOrderFront(None);
                }
                w.setAnimationBehavior(Anim::Default);
            });
        } else {
            // Iterate back-to-front (`recs.iter().rev()`) so WindowServer z-order matches `App A`.
            for rec in recs.iter().rev() {
                let Some(win) = find_nswindow_for_uid(mtm, rec.window_id, false) else {
                    continue;
                };
                if rec.was_minimized {
                    // Keep minimized windows unexpanded (`docs/architecture.md`).
                    win.orderOut(None);
                    unsafe {
                        let _: () = msg_send![&*win, setIgnoresMouseEvents: Bool::NO];
                    }
                    win.setAlphaValue(1.0);
                    win.setAnimationBehavior(Anim::Default);
                    win.miniaturize(None);
                    continue;
                }
                if silent_background && rec.was_fullscreen {
                    // Background fullscreen: stay hidden off-screen without stealing Space/focus;
                    // `SnailDockWorkspaceView` restores fullscreen when the user activates the app.
                    state().deferred_bg_fs.insert(win_ptr(&win));
                    win.orderOut(None);
                    unsafe {
                        let _: () = msg_send![&*win, setIgnoresMouseEvents: Bool::NO];
                    }
                    win.setAlphaValue(1.0);
                    win.setAnimationBehavior(Anim::Default);
                    continue;
                }
                state().deferred_bg_fs.remove(&win_ptr(&win));

                unsafe {
                    let _: () = msg_send![&*win, setIgnoresMouseEvents: Bool::NO];
                }
                win.setAlphaValue(1.0);
                if silent_background {
                    win.orderBack(None);
                } else {
                    win.orderFrontRegardless();
                }
                win.setAnimationBehavior(Anim::Default);

                if rec.is_active || focused_win.is_none() {
                    focused_win = Some(win.clone());
                }
                if enter_fullscreen && rec.was_fullscreen {
                    fs_win = Some(win);
                }
            }
        }

        if activate_focused && !silent_background {
            activate_app_now(&a);
            if let Some(ref fw) = focused_win {
                fw.makeKeyAndOrderFront(None);
            }
        }

        unsafe {
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, commit];
                let _: () = msg_send![cat, flush];
            }
        }

        refresh_cached_key_display(mtm);
        refresh_cached_window_occlusion(mtm);

        if let Some(w) = fs_win {
            if !w.styleMask().contains(Mask::FullScreen) {
                ensure_fullscreen_primary(&w);
                activate_app_now(&a);
                w.makeKeyAndOrderFront(None);
                w.toggleFullScreen(None);
            } else {
                dismiss_fullscreen_relay_cover_on_mt();
            }
        }
    });
}

/// Instantly hide all `NSWindow`s of Old `App A` in an atomic zero-animation `CATransaction`
/// immediately after Candidate `App B` presents its pre-painted window(s).
pub fn macos_hide_all_windows_immediately() {
    if crate::is_remote_worker_mode() || !is_nsapp_initialized() {
        return;
    }
    run_on_macos_main_sync_any(|| {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        unsafe {
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, begin];
                let _: () = msg_send![cat, setDisableActions: Bool::YES];
            }
            for_each_window(mtm, |w| {
                w.setAnimationBehavior(Anim::None);
                let _: () = msg_send![w, setIgnoresMouseEvents: Bool::YES];
                w.orderOut(None);
            });
            if let Some(cat) = AnyClass::get(c"CATransaction") {
                let _: () = msg_send![cat, commit];
                let _: () = msg_send![cat, flush];
            }
        }
    });
}

/// Hide all windows immediately and terminate Old `App A` cleanly without running quit-save hooks.
pub fn macos_fast_relay_terminate() {
    macos_hide_all_windows_immediately();
    let _ = std::thread::Builder::new()
        .name("app-relay-exit-watchdog".into())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(120));
            std::process::exit(0);
        });
    run_on_macos_main_async(|| {
        std::process::exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_pasteboard_plain_text_roundtrip_and_external_overwrite() {
        let pb: Option<Retained<NSPasteboard>> =
            unsafe { msg_send![NSPasteboard::class(), pasteboardWithUniqueName] };
        let Some(pb) = pb else {
            assert_eq!(try_read_system_clipboard_text(), None);
            assert!(!write_system_clipboard_text("sandbox-fallback"));
            return;
        };
        assert_eq!(read_pasteboard_plain_text(&pb), None);

        assert!(write_pasteboard_plain_text(&pb, "in-app copied text"));
        assert_eq!(
            read_pasteboard_plain_text(&pb).as_deref(),
            Some("in-app copied text")
        );

        // Simulate external macOS app overwriting pasteboard with UTF-8 plain text.
        pb.clearContents();
        assert!(pb.setString_forType(
            &ns("从外部浏览器或微信复制的文字 🚀"),
            &ns("public.utf8-plain-text")
        ));
        assert_eq!(
            read_pasteboard_plain_text(&pb).as_deref(),
            Some("从外部浏览器或微信复制的文字 🚀")
        );

        // Simulate legacy app writing NSStringPboardType only.
        pb.clearContents();
        assert!(pb.setString_forType(&ns("legacy app text"), &ns("NSStringPboardType")));
        assert_eq!(
            read_pasteboard_plain_text(&pb).as_deref(),
            Some("legacy app text")
        );

        // Clearing pasteboard (or image-only pasteboard) must return None, never stale text.
        pb.clearContents();
        assert_eq!(read_pasteboard_plain_text(&pb), None);
    }
}
