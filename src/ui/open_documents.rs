//! Show files the operating system hands the app: a double-click in Finder,
//! a file dropped on the Dock icon, "Open With".
//!
//! Windows and Linux start the app with the file as its argument (see
//! `Args::show_file` in `main.rs`), and a launch is all they do. macOS passes
//! no argument: Finder sends an "open documents" Apple Event, at launch and to
//! a running app alike, and AppKit answers it with "S21_HiJack cannot open
//! files in the “S21 HiJack Show” format" unless the app handles it.
//! [`install`] handles it, and the app picks the files up from [`take`] each
//! frame, going through the same unsaved-changes check as Open….

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Files handed over and not yet opened, oldest first.
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Wakes the UI when a file arrives while it is idle.
static REPAINT: OnceLock<eframe::egui::Context> = OnceLock::new();

/// Give the module the UI's context, so an arriving file wakes it up.
pub fn set_repaint_context(ctx: &eframe::egui::Context) {
    let _ = REPAINT.set(ctx.clone());
}

/// Queue a file the OS asked the app to open.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn push(path: PathBuf) {
    tracing::info!(path = %path.display(), "Asked by the system to open a show");
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).push(path);
    if let Some(ctx) = REPAINT.get() {
        ctx.request_repaint();
    }
}

/// The file to open now, if the OS handed any over since the last call. Only
/// one show is open at a time: of several files, the first one is opened.
pub fn take() -> Option<PathBuf> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending.len() > 1 {
        tracing::warn!(
            ignored = pending.len() - 1,
            "Several shows handed over at once: opening the first"
        );
    }
    pending.drain(..).next()
}

#[cfg(target_os = "macos")]
pub use mac::install;

/// Only macOS hands files over by event; elsewhere they come as the argument.
#[cfg(not(target_os = "macos"))]
pub fn install() {}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::PathBuf;
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{AllocAnyThread, MainThreadMarker, define_class, msg_send, sel};
    use objc2_app_kit::NSApplicationWillFinishLaunchingNotification;
    use objc2_foundation::{
        NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSNotificationCenter,
        NSObjectProtocol,
    };

    /// `kCoreEventClass`, `kAEOpenDocuments` and `keyDirectObject`.
    const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const OPEN_DOCUMENTS: u32 = u32::from_be_bytes(*b"odoc");
    const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and the class
        // does not implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "S21HiJackOpenDocumentsHandler"]
        struct OpenDocumentsHandler;

        impl OpenDocumentsHandler {
            #[unsafe(method(handleOpenDocuments:withReplyEvent:))]
            fn handle_open_documents(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                for path in paths_of(event) {
                    super::push(path);
                }
            }
        }

        unsafe impl NSObjectProtocol for OpenDocumentsHandler {}
    );

    /// The files an "open documents" event names: its direct object, a list
    /// of file URLs (or a single one).
    fn paths_of(event: &NSAppleEventDescriptor) -> Vec<PathBuf> {
        // SAFETY: -paramDescriptorForKeyword: takes an AEKeyword (a UInt32)
        // and returns an autoreleased descriptor or nil.
        let direct: Option<Retained<NSAppleEventDescriptor>> =
            unsafe { msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT] };
        let Some(direct) = direct else {
            tracing::warn!("Open-documents event without a direct object");
            return Vec::new();
        };
        let count = direct.numberOfItems();
        let items: Vec<Retained<NSAppleEventDescriptor>> = if count > 0 {
            // Apple Event lists count from 1.
            (1..=count)
                .filter_map(|i| direct.descriptorAtIndex(i))
                .collect()
        } else {
            vec![direct]
        };
        items
            .iter()
            .filter_map(|item| item.fileURLValue())
            .filter_map(|url| url.path())
            .map(|path| PathBuf::from(path.to_string()))
            .collect()
    }

    /// Take over AppKit's "open documents" handler. Called before the event
    /// loop starts, on the main thread. The handler goes in when the app is
    /// about to finish launching: AppKit installs its own default handlers
    /// before then, and the launch's own open-documents event arrives after.
    pub fn install() {
        if MainThreadMarker::new().is_none() {
            tracing::warn!("open documents: install() off the main thread, skipped");
            return;
        }
        let will_finish = RcBlock::new(|_note: NonNull<NSNotification>| install_handler());
        let centre = NSNotificationCenter::defaultCenter();
        // SAFETY: the notification is posted on the main thread (queue nil
        // runs the block there), and the block captures nothing.
        unsafe {
            std::mem::forget(centre.addObserverForName_object_queue_usingBlock(
                Some(NSApplicationWillFinishLaunchingNotification),
                None,
                None,
                &will_finish,
            ));
        }
    }

    fn install_handler() {
        // SAFETY: plain NSObject subclass with no ivars: `init` is all it needs.
        let handler: Retained<OpenDocumentsHandler> =
            unsafe { msg_send![OpenDocumentsHandler::alloc(), init] };
        let manager = NSAppleEventManager::sharedAppleEventManager();
        // SAFETY: the selector is the handler's, with the signature Apple
        // Event handlers have; the class and ID are FourCharCodes (UInt32).
        unsafe {
            let _: () = msg_send![
                &*manager,
                setEventHandler: &*handler,
                andSelector: sel!(handleOpenDocuments:withReplyEvent:),
                forEventClass: CORE_EVENT_CLASS,
                andEventID: OPEN_DOCUMENTS
            ];
        }
        // The event manager does not retain its handlers: keep it for good.
        std::mem::forget(handler);
        tracing::debug!("open documents: Apple Event handler installed");
    }
}
