//! macOS Finder / Dock open-document AppleEvent (`kAEOpenDocuments`) bridge.
//!
//! On macOS, double-clicking a file in Finder, choosing "Open With", or
//! dropping a file onto the Dock icon does NOT pass the path in `argv`; AppKit
//! dispatches a `kCoreEventClass` / `kAEOpenDocuments` (`'aevt'` / `'odoc'`)
//! AppleEvent instead. Standard `winit 0.30` does not implement
//! `application:openURLs:`, so this module registers a lightweight Objective-C
//! `NSAppleEventManager` handler at `NSApplicationWillFinishLaunchingNotification`
//! (before macOS delivers the cold-launch document event) and forwards all
//! received file paths into a thread-safe queue that `viewer-app` drains.
//!
//! All `unsafe` code is confined to this `platform` module (AGENTS.md invariant 6)
//! and uses the stable macOS `libobjc` / `Foundation` / `AppKit` C ABI directly
//! with zero extra crate dependencies.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type WakeupFn = Arc<dyn Fn() + Send + Sync>;

static PENDING_PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static WAKEUP_CALLBACK: Mutex<Option<WakeupFn>> = Mutex::new(None);

/// Enqueues a file path received from the OS and notifies the UI wakeup hook.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn push_pending_open_file(path: PathBuf) {
    if path.as_os_str().is_empty() {
        return;
    }
    if let Ok(mut queue) = PENDING_PATHS.lock() {
        queue.push(path);
    }
    if let Ok(guard) = WAKEUP_CALLBACK.lock() {
        if let Some(ref wakeup) = *guard {
            wakeup();
        }
    }
}

/// Drains all file paths received from macOS Finder / Dock open-document events.
pub fn take_pending_open_files() -> Vec<PathBuf> {
    match PENDING_PATHS.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => Vec::new(),
    }
}

/// Registers a callback invoked whenever macOS delivers a new open-file event
/// (typically `egui::Context::request_repaint`), waking an idle UI loop.
pub fn set_macos_open_file_wakeup(wakeup: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut guard) = WAKEUP_CALLBACK.lock() {
        *guard = Some(Arc::new(wakeup));
    }
    #[cfg(target_os = "macos")]
    macos_impl::ensure_apple_event_handler_registered();
}

/// Installs the macOS `NSApplicationWillFinishLaunchingNotification` observer
/// and `NSAppleEventManager` `'aevt'`/`'odoc'` handler. Call before
/// `eframe::run_native` so cold-launch Finder double-clicks are captured.
/// No-op on non-macOS platforms.
pub fn install_macos_open_file_handler() {
    #[cfg(target_os = "macos")]
    macos_impl::install();
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::{c_char, c_void, CStr};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Once;

    const K_CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const K_AE_OPEN_DOCUMENTS: u32 = u32::from_be_bytes(*b"odoc");
    const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

    static INSTALL_ONCE: Once = Once::new();
    /// Retained singleton `StAnishOpenFileHandler *` stored as pointer address
    /// so it stays alive for the process lifetime and can be re-registered safely.
    static HANDLER_PTR: AtomicUsize = AtomicUsize::new(0);

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_allocateClassPair(
            superclass: *mut c_void,
            name: *const c_char,
            extra_bytes: usize,
        ) -> *mut c_void;
        fn class_addMethod(
            cls: *mut c_void,
            name: *mut c_void,
            imp: *const c_void,
            types: *const c_char,
        ) -> i8;
        fn objc_registerClassPair(cls: *mut c_void);
        fn objc_msgSend();
    }

    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApplicationWillFinishLaunchingNotification: *mut c_void;
    }

    type MsgSend0 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type MsgSendUtf8 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char;
    type MsgSendIsize = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;
    type MsgSendU32RetPtr = unsafe extern "C" fn(*mut c_void, *mut c_void, u32) -> *mut c_void;
    type MsgSendIsizeRetPtr = unsafe extern "C" fn(*mut c_void, *mut c_void, isize) -> *mut c_void;
    type MsgSendSetEventHandler =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void, u32, u32);
    type MsgSendAddObserver = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    );

    unsafe fn msg_send_0(obj: *mut c_void, sel: *mut c_void) -> *mut c_void {
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSend0>(objc_msgSend);
        f(obj, sel)
    }

    unsafe fn msg_send_utf8(obj: *mut c_void, sel: *mut c_void) -> *const c_char {
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendUtf8>(objc_msgSend);
        f(obj, sel)
    }

    unsafe fn msg_send_isize(obj: *mut c_void, sel: *mut c_void) -> isize {
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendIsize>(objc_msgSend);
        f(obj, sel)
    }

    unsafe fn msg_send_u32_ret_ptr(obj: *mut c_void, sel: *mut c_void, arg: u32) -> *mut c_void {
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendU32RetPtr>(objc_msgSend);
        f(obj, sel, arg)
    }

    unsafe fn msg_send_isize_ret_ptr(
        obj: *mut c_void,
        sel: *mut c_void,
        arg: isize,
    ) -> *mut c_void {
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendIsizeRetPtr>(objc_msgSend);
        f(obj, sel, arg)
    }

    unsafe fn register_on_apple_event_manager(handler: *mut c_void) {
        if handler.is_null() {
            return;
        }
        let mgr_cls = objc_getClass(c"NSAppleEventManager".as_ptr());
        if mgr_cls.is_null() {
            return;
        }
        let shared_sel = sel_registerName(c"sharedAppleEventManager".as_ptr());
        let mgr = msg_send_0(mgr_cls, shared_sel);
        if mgr.is_null() {
            return;
        }
        let set_sel =
            sel_registerName(c"setEventHandler:andSelector:forEventClass:andEventID:".as_ptr());
        let open_sel = sel_registerName(c"handleOpenDocuments:withReplyEvent:".as_ptr());
        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendSetEventHandler>(objc_msgSend);
        f(
            mgr,
            set_sel,
            handler,
            open_sel,
            K_CORE_EVENT_CLASS,
            K_AE_OPEN_DOCUMENTS,
        );
    }

    unsafe fn extract_file_path(desc: *mut c_void) -> Option<PathBuf> {
        if desc.is_null() {
            return None;
        }
        let file_url_sel = sel_registerName(c"fileURLValue".as_ptr());
        let url = msg_send_0(desc, file_url_sel);
        if url.is_null() {
            return None;
        }
        let path_sel = sel_registerName(c"path".as_ptr());
        let ns_path = msg_send_0(url, path_sel);
        if ns_path.is_null() {
            return None;
        }
        let utf8_sel = sel_registerName(c"UTF8String".as_ptr());
        let c_str = msg_send_utf8(ns_path, utf8_sel);
        if c_str.is_null() {
            return None;
        }
        let text = CStr::from_ptr(c_str).to_string_lossy();
        if text.is_empty() {
            None
        } else {
            Some(PathBuf::from(text.into_owned()))
        }
    }

    extern "C" fn handle_will_finish_launching(
        this: *mut c_void,
        _cmd: *mut c_void,
        _notification: *mut c_void,
    ) {
        // SAFETY: `this` is our retained `StAnishOpenFileHandler` singleton on the
        // AppKit main thread inside `NSApplicationWillFinishLaunchingNotification`.
        unsafe {
            register_on_apple_event_manager(this);
        }
    }

    extern "C" fn handle_open_documents(
        _this: *mut c_void,
        _cmd: *mut c_void,
        event: *mut c_void,
        _reply_event: *mut c_void,
    ) {
        if event.is_null() {
            return;
        }
        // SAFETY: `event` is a valid `NSAppleEventDescriptor *` passed by AppKit
        // on the main thread for `kAEOpenDocuments`.
        unsafe {
            let param_sel = sel_registerName(c"paramDescriptorForKeyword:".as_ptr());
            let direct = msg_send_u32_ret_ptr(event, param_sel, KEY_DIRECT_OBJECT);
            if direct.is_null() {
                return;
            }
            let count_sel = sel_registerName(c"numberOfItems".as_ptr());
            let count = msg_send_isize(direct, count_sel);
            if count > 0 {
                let at_index_sel = sel_registerName(c"descriptorAtIndex:".as_ptr());
                for idx in 1..=count {
                    let item = msg_send_isize_ret_ptr(direct, at_index_sel, idx);
                    if let Some(path) = extract_file_path(item) {
                        super::push_pending_open_file(path);
                    }
                }
            } else if let Some(path) = extract_file_path(direct) {
                super::push_pending_open_file(path);
            }
        }
    }

    pub(super) fn install() {
        INSTALL_ONCE.call_once(|| {
            // SAFETY: Registers a single `NSObject` subclass and attaches it to
            // `NSNotificationCenter` and `NSAppleEventManager` on the main thread
            // before `eframe::run_native` starts the AppKit run loop.
            unsafe {
                let superclass = objc_getClass(c"NSObject".as_ptr());
                if superclass.is_null() {
                    return;
                }
                let mut cls = objc_getClass(c"StAnishOpenFileHandler".as_ptr());
                if cls.is_null() {
                    cls = objc_allocateClassPair(superclass, c"StAnishOpenFileHandler".as_ptr(), 0);
                    if cls.is_null() {
                        return;
                    }
                    let will_launch_sel = sel_registerName(c"handleWillFinishLaunching:".as_ptr());
                    let open_docs_sel =
                        sel_registerName(c"handleOpenDocuments:withReplyEvent:".as_ptr());
                    class_addMethod(
                        cls,
                        will_launch_sel,
                        handle_will_finish_launching as *const () as *const c_void,
                        c"v@:@".as_ptr(),
                    );
                    class_addMethod(
                        cls,
                        open_docs_sel,
                        handle_open_documents as *const () as *const c_void,
                        c"v@:@@".as_ptr(),
                    );
                    objc_registerClassPair(cls);
                }

                let alloc_sel = sel_registerName(c"alloc".as_ptr());
                let init_sel = sel_registerName(c"init".as_ptr());
                let raw = msg_send_0(cls, alloc_sel);
                if raw.is_null() {
                    return;
                }
                let handler = msg_send_0(raw, init_sel);
                if handler.is_null() {
                    return;
                }
                HANDLER_PTR.store(handler as usize, Ordering::Release);

                // Register for `NSApplicationWillFinishLaunchingNotification` so our
                // `odoc` handler is installed right before AppKit dispatches the
                // cold-launch open-document AppleEvent.
                let nc_cls = objc_getClass(c"NSNotificationCenter".as_ptr());
                if !nc_cls.is_null() {
                    let default_sel = sel_registerName(c"defaultCenter".as_ptr());
                    let center = msg_send_0(nc_cls, default_sel);
                    if !center.is_null() {
                        let add_obs_sel =
                            sel_registerName(c"addObserver:selector:name:object:".as_ptr());
                        let will_launch_sel =
                            sel_registerName(c"handleWillFinishLaunching:".as_ptr());
                        let f = std::mem::transmute::<unsafe extern "C" fn(), MsgSendAddObserver>(
                            objc_msgSend,
                        );
                        f(
                            center,
                            add_obs_sel,
                            handler,
                            will_launch_sel,
                            NSApplicationWillFinishLaunchingNotification,
                            std::ptr::null_mut(),
                        );
                    }
                }

                // Also register immediately in case AppKit is already initialized.
                register_on_apple_event_manager(handler);
            }
        });
    }

    pub(super) fn ensure_apple_event_handler_registered() {
        let ptr = HANDLER_PTR.load(Ordering::Acquire) as *mut c_void;
        if !ptr.is_null() {
            // SAFETY: `ptr` is the retained singleton created in `install()`.
            unsafe {
                register_on_apple_event_manager(ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn pending_queue_enqueues_drains_and_invokes_wakeup() {
        let _ = take_pending_open_files();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        set_macos_open_file_wakeup(move || {
            hits_clone.fetch_add(1, Ordering::SeqCst);
        });

        push_pending_open_file(PathBuf::from("/tmp/example.png"));
        push_pending_open_file(PathBuf::from(""));
        let drained = take_pending_open_files();
        assert_eq!(drained, vec![PathBuf::from("/tmp/example.png")]);
        assert!(take_pending_open_files().is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
