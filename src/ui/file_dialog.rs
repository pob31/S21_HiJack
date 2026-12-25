//! File dialogs that leave the UI running. A blocking dialog stopped the UI
//! thread, so Stream Deck presses and macro GOs piled up behind it and all ran
//! when it closed.
//!
//! The dialog is created on the UI thread, where macOS needs it, and its
//! answer awaited on the runtime. The rest of the app goes on meanwhile, so
//! whoever gets the answer must not assume that nothing changed: the show may
//! be another one (see [`Purpose::SaveShow`]).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use super::UiEvent;

/// What the path picked in a dialog is for.
#[derive(Clone, Debug, PartialEq)]
pub enum Purpose {
    OpenShow,
    /// Save the show under the name picked. `show` is
    /// [`show_switch::current_show`](super::show_switch::current_show) as the
    /// dialog opened: the name was picked for that show and no other.
    SaveShow {
        show: u64,
    },
    /// The console session to write a report on.
    ReportSession,
    /// Where to write the report on `session`.
    ReportOutput {
        session: PathBuf,
    },
}

static OPEN: AtomicBool = AtomicBool::new(false);

/// The one file dialog that may be open, until this is dropped.
#[derive(Debug)]
pub struct OpenDialog(());

impl Drop for OpenDialog {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::SeqCst);
    }
}

/// Take the right to open a dialog, or `None` while another one is open.
/// Call before creating it.
pub fn claim() -> Option<OpenDialog> {
    (!OPEN.swap(true, Ordering::SeqCst)).then_some(OpenDialog(()))
}

/// What to tell the operator when [`claim`] says no.
pub const ALREADY_OPEN: &str =
    "A file dialog is already open, perhaps behind this window: answer it first";

/// Which dialog to open.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Pick,
    Save,
}

/// Open `dialog`; its answer comes as [`UiEvent::FileDialogDone`]. Call on the
/// UI thread. Returns false, opening nothing, while another dialog is open.
pub fn open(
    dialog: rfd::AsyncFileDialog,
    kind: Kind,
    purpose: Purpose,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) -> bool {
    let Some(claimed) = claim() else {
        return false;
    };
    // Shown by these calls on macOS and Windows, by the first poll on Linux.
    let answer: std::pin::Pin<Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>> = match kind
    {
        Kind::Pick => Box::pin(dialog.pick_file()),
        Kind::Save => Box::pin(dialog.save_file()),
    };
    let tx = ui_tx.clone();
    runtime.spawn(async move {
        let path = answer.await.map(|file| file.path().to_path_buf());
        drop(claimed);
        let _ = tx.send(UiEvent::FileDialogDone { purpose, path });
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_dialog_at_a_time() {
        let first = claim().expect("none open");
        assert!(claim().is_none());
        drop(first);
        assert!(claim().is_some());
    }
}
