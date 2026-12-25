//! Shared `TriggerEvent` dispatcher (audit L1).
//!
//! Both the headless daemon (`main.rs`) and the UI's setup-tab connect path
//! drive an identical `match TriggerEvent { ... }` block — go-next, fire-cue,
//! macro-fire, snapshot-recall, etc. Adding a new variant means editing both,
//! and the two copies have already drifted slightly (silent-fail vs. warn on
//! missing snapshot, "Cue …" vs. "Trigger …" log prefix). This module is the
//! single source of truth.
//!
//! Behavior contract:
//! - Missing-snapshot lookup logs at `warn!`. Silent-fail in the UI copy was
//!   not load-bearing.
//! - `/cue/current` is answered from the trigger listener's own socket.
//! - Log messages use the `"Trigger {KIND} …"` prefix uniformly.

use std::sync::Arc;

use rosc::OscType;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::console::cue_manager::CueManager;
use crate::console::macro_engine::MacroEngine;
use crate::console::macro_manager::MacroManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::SnapshotEngine;
use crate::osc::trigger_listener::{self, TriggerEvent};

/// What an incoming trigger asks for, to tell the operator about one that
/// Offline mode ignored. `None` for a query, which moves nothing.
pub fn describe(event: &TriggerEvent) -> Option<String> {
    Some(match event {
        TriggerEvent::GoNext => "GO".into(),
        TriggerEvent::GoPrevious => "PREV".into(),
        TriggerEvent::FireCue(number) => format!("cue {number}"),
        TriggerEvent::QueryCurrent { .. } => return None,
        TriggerEvent::MacroFire(name) => format!("macro '{name}'"),
        TriggerEvent::SnapshotRecall { identifier, .. } => {
            format!("recall of snapshot '{identifier}'")
        }
    })
}

/// Run a single `TriggerEvent` against the shared manager handles.
pub async fn handle_trigger_event(
    event: TriggerEvent,
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    macro_manager: &Arc<RwLock<MacroManager>>,
    macro_engine: &Arc<MacroEngine>,
    snapshot_engine: &Arc<SnapshotEngine>,
) {
    match event {
        TriggerEvent::GoNext => {
            fire_go(cue_manager, palette_manager, snapshot_engine).await;
        }
        TriggerEvent::GoPrevious => {
            fire_prev(cue_manager, palette_manager, snapshot_engine).await;
        }
        TriggerEvent::FireCue(number) => {
            recall_cue_with_label(cue_manager, palette_manager, snapshot_engine, "FIRE", |m| {
                m.fire_cue_number(number).cloned()
            })
            .await;
        }
        TriggerEvent::QueryCurrent { reply_addr, socket } => {
            let mgr = cue_manager.read().await;
            let current = mgr.current_cue_number().unwrap_or(-1.0);
            drop(mgr);
            let Some(socket) = socket else {
                return;
            };
            info!(current, %reply_addr, "Trigger /cue/current → reply");
            if let Err(e) = trigger_listener::send_reply(
                &socket,
                reply_addr,
                "/cue/current",
                vec![OscType::Float(current)],
            )
            .await
            {
                warn!(%reply_addr, "Trigger /cue/current: reply not sent: {e}");
            }
        }
        TriggerEvent::MacroFire(name) => {
            let mgr = macro_manager.read().await;
            let Some(macro_def) = mgr.find_by_name_or_id(&name).cloned() else {
                warn!(name, "Trigger MacroFire: macro not found");
                return;
            };
            drop(mgr);
            // Spawned like a snapshot recall: a macro with delays used to
            // hold the trigger loop, queueing the GOs behind it.
            let engine = macro_engine.clone();
            tokio::spawn(async move {
                let result = engine.execute(&macro_def).await;
                info!(
                    name = %result.macro_name,
                    executed = result.steps_executed,
                    skipped = result.steps_skipped,
                    "Trigger MacroFire complete"
                );
            });
        }
        TriggerEvent::SnapshotRecall {
            identifier,
            ignore_scope,
        } => {
            let mgr = cue_manager.read().await;
            let Some(snapshot) = mgr.resolve_snapshot(&identifier).cloned() else {
                warn!(identifier, "Trigger SnapshotRecall: snapshot not found");
                return;
            };
            drop(mgr);
            // Clone palettes and drop the read guard before the recall await
            // (avoids the palette<->state ABBA deadlock; see palette_tracker.rs).
            let palettes = palette_manager.read().await.palettes.clone();
            let scope = snapshot.scope.clone();
            // Spawn the recall so the trigger event loop never blocks behind a
            // long fade — otherwise a MIDI/OSC GO arriving mid-fade would
            // queue instead of superseding it ("latest cue wins").
            // The claim is made here, so that a GO right behind it counts as
            // the later one.
            let engine = snapshot_engine.clone();
            let claim = engine.claim_recall();
            tokio::spawn(async move {
                let result = engine
                    .recall_claimed(claim, &snapshot, &scope, &palettes, ignore_scope)
                    .await;
                info!(
                    identifier,
                    ignore_scope,
                    sent = result.parameters_sent,
                    cancelled = result.cancelled,
                    "Trigger SnapshotRecall complete"
                );
            });
        }
    }
}

/// GO: advance to the next cue and recall it.
pub async fn fire_go(
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Arc<SnapshotEngine>,
) {
    recall_cue_with_label(cue_manager, palette_manager, snapshot_engine, "GO", |m| {
        m.go_next().cloned()
    })
    .await;
}

/// Go back to the previous cue and recall it.
pub async fn fire_prev(
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Arc<SnapshotEngine>,
) {
    recall_cue_with_label(cue_manager, palette_manager, snapshot_engine, "PREV", |m| {
        m.go_previous().cloned()
    })
    .await;
}

/// Common cue-recall path used by `GoNext` / `GoPrevious` / `FireCue`. The
/// `pick` closure runs under the cue-manager **write** lock and returns the
/// cue (cloned) the operator advanced to, or `None` if no cue moved (e.g.
/// `go_next` past the end of the list).
async fn recall_cue_with_label<F>(
    cue_manager: &Arc<RwLock<CueManager>>,
    palette_manager: &Arc<RwLock<PaletteManager>>,
    snapshot_engine: &Arc<SnapshotEngine>,
    label: &'static str,
    pick: F,
) where
    F: FnOnce(&mut CueManager) -> Option<crate::model::snapshot::Cue>,
{
    let mut mgr = cue_manager.write().await;
    let Some(cue) = pick(&mut mgr) else {
        return;
    };
    let snapshot = cue
        .snapshot_id
        .and_then(|id| mgr.get_snapshot(&id).cloned());
    if cue.snapshot_id.is_some() && snapshot.is_none() {
        warn!(snapshot_id = ?cue.snapshot_id, label, "Trigger: snapshot not found for cue");
    }
    let claim = snapshot_engine.claim_cue(&cue, snapshot.as_ref());
    drop(mgr);
    // Clone palettes and drop the read guard before the recall await (avoids the
    // palette<->state ABBA deadlock; see palette_tracker.rs).
    let palettes = palette_manager.read().await.palettes.clone();
    // Spawn the recall (mirrors cue_transport.rs): cue-pointer moves above
    // stay strictly ordered under the write lock, and the claims with them, but the engine await must
    // not block this event loop — a rapid second trigger has to be able to
    // supersede an in-flight fade, not queue behind it.
    let engine = snapshot_engine.clone();
    tokio::spawn(async move {
        let result = engine
            .recall_cue_claimed(claim, &cue, snapshot.as_ref(), &palettes, false)
            .await;
        info!(
            label,
            sent = result.parameters_sent,
            cancelled = result.cancelled,
            "Trigger {label} recall complete"
        );
    });
}

#[cfg(test)]
mod tests {
    //! End-to-end integration tests for the trigger dispatch chain (audit M7).
    //!
    //! Each test wires up real `CueManager` / `MacroManager` /
    //! `SnapshotEngine` / `MacroEngine` instances and a sink UDP socket that
    //! plays the role of the console. `SnapshotEngine` sends parameter OSC
    //! messages to the sink; the test verifies that at least one packet
    //! arrives within a short timeout — proving the trigger event reached the
    //! engine and the engine actually ran.

    use super::*;
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::time::Duration;

    use crate::console::cue_manager::CueManager;
    use crate::console::macro_engine::MacroEngine;
    use crate::console::macro_manager::MacroManager;
    use crate::console::palette_manager::PaletteManager;
    use crate::console::snapshot_engine::SnapshotEngine;
    use crate::model::channel::ChannelId;
    use crate::model::config::ConsoleConfig;
    use crate::model::parameter::{
        ParameterAddress, ParameterPath, ParameterSection, ParameterValue,
    };
    use crate::model::snapshot::{
        ChannelScope, Cue, CueList, ScopeTemplate, Snapshot, SnapshotData, SnapshotKind,
    };
    use crate::model::state::ConsoleState;
    use crate::osc::client::OscClient;
    use tokio::net::UdpSocket;
    use tokio::sync::RwLock;

    /// Fixture: bind a sink socket on a random port and build a
    /// `SnapshotEngine` whose sender targets that sink. Returns the engine,
    /// the state mirror, and the sink (so the test can recv_from it).
    async fn setup_engine_with_sink() -> (Arc<SnapshotEngine>, Arc<RwLock<ConsoleState>>, UdpSocket)
    {
        // Sink socket — plays the role of the "console". Bind to ephemeral
        // port so tests don't conflict.
        let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sink_addr = sink.local_addr().unwrap();

        // Engine sends to the sink.
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, sink_addr, None).await.unwrap();
        let (sender, _rx) = client.into_parts();
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let pace = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let engine = SnapshotEngine::new(state.clone(), sender, pace);
        (Arc::new(engine), state, sink)
    }

    /// Drain any pending packets at the sink and report how many arrived.
    /// 100 ms timeout is plenty for loopback sends with no real network.
    /// A trigger recall goes through the same engine as every other recall,
    /// so the show's safe holds its parameters back: nothing reaches the
    /// console for a snapshot whose only value is safed.
    #[tokio::test]
    async fn snapshot_recall_via_dispatch_honours_the_safe() {
        use crate::model::parameter_safe::{ParameterSafe, SharedParameterSafe};

        let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let client = OscClient::new(local, sink.local_addr().unwrap(), None)
            .await
            .unwrap();
        let (sender, _rx) = client.into_parts();
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let pace = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut engine = SnapshotEngine::new(state.clone(), sender, pace);

        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        let mut safe = ParameterSafe::default();
        safe.channel_paths
            .entry(addr.channel.clone())
            .or_default()
            .insert(addr.parameter.clone());
        engine.set_parameter_safe(SharedParameterSafe::new(safe));
        let engine = Arc::new(engine);

        let mut data = SnapshotData::new();
        data.values
            .insert(addr.clone(), ParameterValue::Float(-10.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnRecall);
        let mut mgr_inner = CueManager::new(CueList::default());
        mgr_inner.add_snapshot(snapshot);
        let cue_mgr = Arc::new(RwLock::new(mgr_inner));

        // Scoped and "full" trigger recalls alike.
        for ignore_scope in [false, true] {
            handle_trigger_event(
                TriggerEvent::SnapshotRecall {
                    identifier: "Verse 1".into(),
                    ignore_scope,
                },
                &cue_mgr,
                &empty_palette_manager(),
                &empty_macro_manager(),
                &empty_macro_engine().await,
                &engine,
            )
            .await;
        }

        assert_eq!(count_packets_on_sink(&sink).await, 0);
        assert_eq!(state.read().await.get(&addr), None);
    }

    /// Audit osc-integration-6: `/cue/current` had no answer in the app, and
    /// headless one from another port than the one asked.
    #[tokio::test]
    async fn a_cue_query_is_answered_from_the_trigger_port() {
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap();
        drop(probe);
        let mut events = crate::osc::trigger_listener::TriggerListener::start(port)
            .await
            .unwrap();
        let asker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let query = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
            addr: "/cue/current".into(),
            args: vec![],
        }))
        .unwrap();
        asker.send_to(&query, port).await.unwrap();
        let wait = Duration::from_secs(2);
        let event = tokio::time::timeout(wait, events.recv()).await.unwrap();

        let mut cues = CueManager::new(CueList::default());
        cues.add_cue(Cue::new(2.5, "two and a half".into()));
        cues.go_next();
        let (engine, _state, _sink) = setup_engine_with_sink().await;
        handle_trigger_event(
            event.unwrap(),
            &Arc::new(RwLock::new(cues)),
            &empty_palette_manager(),
            &empty_macro_manager(),
            &empty_macro_engine().await,
            &engine,
        )
        .await;

        let mut buf = [0u8; 256];
        let (n, from) = tokio::time::timeout(wait, asker.recv_from(&mut buf))
            .await
            .expect("an answer")
            .unwrap();
        assert_eq!(from, port);
        let (_, packet) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
        let rosc::OscPacket::Message(answer) = packet else {
            panic!("{packet:?}")
        };
        assert_eq!(answer.addr, "/cue/current");
        assert_eq!(answer.args, vec![OscType::Float(2.5)]);
    }

    async fn count_packets_on_sink(sink: &UdpSocket) -> usize {
        let mut buf = vec![0u8; 65536];
        let mut count = 0;
        while let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(100), sink.recv_from(&mut buf)).await
        {
            count += 1;
        }
        count
    }

    fn empty_palette_manager() -> Arc<RwLock<PaletteManager>> {
        Arc::new(RwLock::new(PaletteManager::new()))
    }

    fn empty_macro_manager() -> Arc<RwLock<MacroManager>> {
        Arc::new(RwLock::new(MacroManager::new()))
    }

    async fn empty_macro_engine() -> Arc<MacroEngine> {
        // Macro engine isn't exercised in the snapshot tests below — passing
        // a real one is fine because handle_trigger_event won't reach it.
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let client = OscClient::new(local, remote, None).await.unwrap();
        let (sender, _rx) = client.into_parts();
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let macro_mgr = Arc::new(RwLock::new(
            crate::console::macro_manager::MacroManager::new(),
        ));
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel::<crate::ui::UiEvent>();
        let pace = Arc::new(std::sync::atomic::AtomicU64::new(0));
        Arc::new(MacroEngine::new(state, sender, macro_mgr, ui_tx, pace))
    }

    #[tokio::test]
    async fn snapshot_recall_via_dispatch_fires_engine() {
        let (engine, state, sink) = setup_engine_with_sink().await;

        // Live state: Input(1) Fader at 0 dB.
        let addr = ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(0.0));

        // Snapshot moves Fader to -10 dB on Input(1).
        let mut data = SnapshotData::new();
        data.values.insert(addr, ParameterValue::Float(-10.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(1),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Verse 1".into(), scope, data, SnapshotKind::ApplyOnSave);

        let mut mgr_inner = CueManager::new(CueList::default());
        mgr_inner.add_snapshot(snapshot);
        let cue_mgr = Arc::new(RwLock::new(mgr_inner));

        // Dispatch a SnapshotRecall trigger by name.
        handle_trigger_event(
            TriggerEvent::SnapshotRecall {
                identifier: "Verse 1".into(),
                ignore_scope: false,
            },
            &cue_mgr,
            &empty_palette_manager(),
            &empty_macro_manager(),
            &empty_macro_engine().await,
            &engine,
        )
        .await;

        // Engine should have sent at least the one Fader packet to the sink.
        let received = count_packets_on_sink(&sink).await;
        assert!(
            received >= 1,
            "expected at least 1 OSC packet at sink, got {received}"
        );
    }

    /// A `/macro/fire` doesn't hold the trigger loop while the macro runs:
    /// a GO right after it used to queue behind every delay in the macro.
    #[tokio::test]
    async fn macro_fire_does_not_block_the_trigger_loop() {
        use crate::model::macro_def::{MacroDef, MacroStep, MacroStepMode};
        let (engine, _state, _sink) = setup_engine_with_sink().await;
        let slow = MacroDef::new(
            "Slow".into(),
            vec![MacroStep::parameter(
                ParameterAddress {
                    channel: ChannelId::Input(1),
                    parameter: ParameterPath::Mute,
                },
                MacroStepMode::Fixed(ParameterValue::Bool(true)),
                5_000,
            )],
        );
        let macros = empty_macro_manager();
        macros.write().await.add_macro(slow);

        let fired = tokio::time::timeout(
            Duration::from_millis(500),
            handle_trigger_event(
                TriggerEvent::MacroFire("Slow".into()),
                &Arc::new(RwLock::new(CueManager::new(CueList::default()))),
                &empty_palette_manager(),
                &macros,
                &empty_macro_engine().await,
                &engine,
            ),
        )
        .await;
        assert!(fired.is_ok(), "the trigger loop waited for the macro");
    }

    #[tokio::test]
    async fn fire_cue_via_dispatch_fires_engine() {
        let (engine, state, sink) = setup_engine_with_sink().await;

        let addr = ParameterAddress {
            channel: ChannelId::Input(2),
            parameter: ParameterPath::Fader,
        };
        state
            .write()
            .await
            .update(addr.clone(), ParameterValue::Float(0.0));

        let mut data = SnapshotData::new();
        data.values.insert(addr, ParameterValue::Float(-15.0));
        let scope = ScopeTemplate::new(
            "S".into(),
            vec![ChannelScope::from_sections(
                ChannelId::Input(2),
                HashSet::from([ParameterSection::FaderMutePan]),
            )],
        );
        let snapshot = Snapshot::new("Chorus".into(), scope, data, SnapshotKind::ApplyOnSave);
        let snapshot_id = snapshot.id;

        let mut mgr_inner = CueManager::new(CueList::default());
        mgr_inner.add_snapshot(snapshot);
        // Add a cue that points at the snapshot, so FireCue(1.0) works.
        mgr_inner
            .cue_list
            .cues
            .push(Cue::new(1.0, "Cue 1".into()).with_snapshot_id(snapshot_id));
        let cue_mgr = Arc::new(RwLock::new(mgr_inner));

        handle_trigger_event(
            TriggerEvent::FireCue(1.0),
            &cue_mgr,
            &empty_palette_manager(),
            &empty_macro_manager(),
            &empty_macro_engine().await,
            &engine,
        )
        .await;

        let received = count_packets_on_sink(&sink).await;
        assert!(
            received >= 1,
            "expected at least 1 OSC packet at sink for FireCue, got {received}"
        );
    }

    #[tokio::test]
    async fn snapshot_recall_unknown_identifier_is_silent() {
        // No snapshot named "Bogus" — dispatch should warn and return.
        // The test passes if it doesn't panic; sink should receive nothing.
        let (engine, _state, sink) = setup_engine_with_sink().await;

        let cue_mgr = Arc::new(RwLock::new(CueManager::new(CueList::default())));

        handle_trigger_event(
            TriggerEvent::SnapshotRecall {
                identifier: "Bogus".into(),
                ignore_scope: false,
            },
            &cue_mgr,
            &empty_palette_manager(),
            &empty_macro_manager(),
            &empty_macro_engine().await,
            &engine,
        )
        .await;

        let received = count_packets_on_sink(&sink).await;
        assert_eq!(received, 0, "no packets expected for unknown snapshot");
    }
}
