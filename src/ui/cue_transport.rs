//! Cue transport — fire GO / PREV from the top-bar transport strip.
//!
//! Replaces the dedicated Live tab's playback controls. Both helpers
//! advance the [`CueManager`] under its write lock, recall the bound
//! snapshot via [`SnapshotEngine::recall_cue`], and emit a
//! [`UiEvent::CueRecalled`] for any UI that wants to react.

use std::sync::Arc;

use tokio::sync::RwLock;

use super::UiEvent;
use crate::console::cue_manager::CueManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::SnapshotEngine;

/// Advance the cue list to the next cue and recall its snapshot. No-op
/// when the cue list is empty, or, with a [`UiEvent::CueNotFired`], when the
/// snapshot engine isn't ready yet (no console connection).
pub fn fire_go(
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(engine) = snapshot_engine.clone() else {
        let _ = ui_tx.send(UiEvent::CueNotFired);
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pmgr_arc = palette_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let mut mgr = cue_mgr.write().await;
        if let Some(cue) = mgr.go_next() {
            let cue = cue.clone();
            let snapshot = cue
                .snapshot_id
                .and_then(|id| mgr.get_snapshot(&id).cloned());
            let claim = engine.claim_cue(&cue, snapshot.as_ref());
            drop(mgr);
            // Clone the palettes and DROP the palette-manager read guard BEFORE
            // awaiting the recall. Holding it across the recall (which takes
            // state.write per param) is one arm of an ABBA deadlock with the
            // palette-absorb loop (state.read -> palette.write); see
            // palette_tracker.rs.
            let palettes = pmgr_arc.read().await.palettes.clone();
            let result = engine
                .recall_cue_claimed(claim, &cue, snapshot.as_ref(), &palettes, false)
                .await;
            let _ = tx.send(UiEvent::CueRecalled {
                cue_number: cue.cue_number,
                params_sent: result.parameters_sent,
            });
        }
    });
}

/// Advance the current-cue pointer to the next cue WITHOUT recalling it
/// (the "skip" action). Sends nothing to the console — it only moves the
/// marker so the next GO fires the cue after the skipped one. The top-bar
/// label re-reads the current cue each frame, so no event is needed.
pub fn fire_skip(cue_manager: &Arc<RwLock<CueManager>>, runtime: &tokio::runtime::Handle) {
    let cue_mgr = cue_manager.clone();
    runtime.spawn(async move {
        cue_mgr.write().await.skip_next();
    });
}

/// Undo the last recall (whether fired from a cue or a direct snapshot recall):
/// re-send the pre-recall parameter values. The engine force-sends, so this
/// works even when the live mirror lags. No-op if there's nothing to undo.
pub fn fire_undo(
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(engine) = snapshot_engine.clone() else {
        return;
    };
    let tx = ui_tx.clone();
    runtime.spawn(async move {
        if let Some(result) = engine.undo_recall().await {
            let _ = tx.send(UiEvent::SnapshotRecalled {
                name: "Undo".into(),
                params_sent: result.parameters_sent,
            });
        }
    });
}

/// Make a cue current WITHOUT recalling it (the cue-list popup's row click).
/// Repositions the playhead so the next GO fires the following cue. Sends
/// nothing to the console.
pub fn set_current_cue(
    id: uuid::Uuid,
    cue_manager: &Arc<RwLock<CueManager>>,
    runtime: &tokio::runtime::Handle,
) {
    let cue_mgr = cue_manager.clone();
    runtime.spawn(async move {
        cue_mgr.write().await.set_current_cue_id(id);
    });
}

/// Fire a specific cue by id (the cue-list popup's per-cue Fire button):
/// make it the current cue and recall its snapshot. Same no-op semantics as
/// [`fire_go`] when the engine isn't ready.
pub fn fire_cue_by_id(
    id: uuid::Uuid,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(engine) = snapshot_engine.clone() else {
        let _ = ui_tx.send(UiEvent::CueNotFired);
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pmgr_arc = palette_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let mut mgr = cue_mgr.write().await;
        if let Some(cue) = mgr.fire_cue_id(id) {
            let cue = cue.clone();
            let snapshot = cue
                .snapshot_id
                .and_then(|id| mgr.get_snapshot(&id).cloned());
            let claim = engine.claim_cue(&cue, snapshot.as_ref());
            drop(mgr);
            // Clone the palettes and DROP the palette-manager read guard BEFORE
            // awaiting the recall. Holding it across the recall (which takes
            // state.write per param) is one arm of an ABBA deadlock with the
            // palette-absorb loop (state.read -> palette.write); see
            // palette_tracker.rs.
            let palettes = pmgr_arc.read().await.palettes.clone();
            let result = engine
                .recall_cue_claimed(claim, &cue, snapshot.as_ref(), &palettes, false)
                .await;
            let _ = tx.send(UiEvent::CueRecalled {
                cue_number: cue.cue_number,
                params_sent: result.parameters_sent,
            });
        }
    });
}

/// Step the cue list to the previous cue and recall its snapshot. Same
/// no-op semantics as [`fire_go`].
pub fn fire_prev(
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Option<Arc<SnapshotEngine>>,
    runtime: &tokio::runtime::Handle,
    ui_tx: &std::sync::mpsc::Sender<UiEvent>,
) {
    let Some(engine) = snapshot_engine.clone() else {
        let _ = ui_tx.send(UiEvent::CueNotFired);
        return;
    };
    let cue_mgr = cue_manager.clone();
    let pmgr_arc = palette_manager.clone();
    let tx = ui_tx.clone();

    runtime.spawn(async move {
        let mut mgr = cue_mgr.write().await;
        if let Some(cue) = mgr.go_previous() {
            let cue = cue.clone();
            let snapshot = cue
                .snapshot_id
                .and_then(|id| mgr.get_snapshot(&id).cloned());
            let claim = engine.claim_cue(&cue, snapshot.as_ref());
            drop(mgr);
            // Clone the palettes and DROP the palette-manager read guard BEFORE
            // awaiting the recall. Holding it across the recall (which takes
            // state.write per param) is one arm of an ABBA deadlock with the
            // palette-absorb loop (state.read -> palette.write); see
            // palette_tracker.rs.
            let palettes = pmgr_arc.read().await.palettes.clone();
            let result = engine
                .recall_cue_claimed(claim, &cue, snapshot.as_ref(), &palettes, false)
                .await;
            let _ = tx.send(UiEvent::CueRecalled {
                cue_number: cue.cue_number,
                params_sent: result.parameters_sent,
            });
        }
    });
}
