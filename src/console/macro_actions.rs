//! Macro steps that act on the app rather than write a parameter.
//!
//! The macro engine only emits a [`UiEvent`] for them. The UI thread carries
//! them out in `HiJackApp::drain_events`, [`HeadlessActions`] does in headless
//! mode, and both through the functions here.

use std::sync::Arc;

use rosc::{OscMessage, OscType};
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

use crate::console::cue_manager::CueManager;
use crate::console::palette_manager::PaletteManager;
use crate::console::snapshot_engine::{PaletteTurn, SnapshotEngine};
use crate::console::trigger_dispatch;
use crate::model::channel::ChannelId;
use crate::model::palette::ChannelPalette;
use crate::model::snapshot::Cue;
use crate::osc::godot_client::GoDotClient;
use crate::osc::qlab_client::QLabClient;
use crate::ui::UiEvent;

/// "Recall Snapshot": recall it outside the cue list. Returns once the recall
/// has its place in the order of GOs; it then runs on a task of its own.
pub async fn recall_snapshot(
    engine: Option<Arc<SnapshotEngine>>,
    cue_manager: &RwLock<CueManager>,
    palette_manager: &RwLock<PaletteManager>,
    id: Uuid,
) -> Result<(), String> {
    let Some(engine) = engine else {
        return Err("Macro: snapshot recall — engine not available".into());
    };
    let snapshot = cue_manager.read().await.snapshots.get(&id).cloned();
    let Some(snapshot) = snapshot else {
        return Err(format!("Macro: snapshot recall — id {id} not found"));
    };
    // Build a synthetic Cue wrapping this snapshot — `recall_cue` is the path
    // that already handles fades + dirty tracking + recall scope. Cue number
    // `0.0` signals "no cue context" since we're bypassing the list.
    let cue = Cue::new(0.0, format!("(macro) {}", snapshot.name)).with_snapshot_id(id);
    let claim = engine.claim_cue(&cue, Some(&snapshot));
    // Clone palettes and drop the read guard before the recall await (avoids
    // the palette<->state ABBA deadlock with the absorb loop; see
    // palette_tracker.rs).
    let palettes = palette_manager.read().await.palettes.clone();
    tokio::spawn(async move {
        engine
            .recall_cue_claimed(claim, &cue, Some(&snapshot), &palettes, false)
            .await;
    });
    Ok(())
}

/// "Recall Palette", with its place in the order of GOs. Claimed with the
/// palettes at hand: waiting for them later could block the recall ahead of it.
pub struct PaletteRecall {
    engine: Arc<SnapshotEngine>,
    palette: ChannelPalette,
    turn: PaletteTurn,
}

impl PaletteRecall {
    pub fn claim(
        engine: Option<Arc<SnapshotEngine>>,
        palettes: &PaletteManager,
        id: Uuid,
    ) -> Result<Self, String> {
        let problem = match (engine, palettes.palettes.get(&id)) {
            (None, _) => "not connected",
            (_, None) => "the palette no longer exists",
            (Some(engine), Some(palette)) => {
                return Ok(Self {
                    palette: palette.clone(),
                    turn: engine.claim_palette(),
                    engine,
                });
            }
        };
        Err(format!("Recall Palette: {problem}"))
    }

    /// Put the palette on `channel`. The error also names values that were
    /// left out.
    pub async fn run(self, channel: &ChannelId) -> Result<(), String> {
        let (engine, palette) = (&self.engine, &self.palette);
        let name = &palette.name;
        let problem = match engine
            .apply_palette_claimed(self.turn, palette, channel)
            .await
        {
            (0, _) if engine.is_offline() => {
                format!("'{name}' not sent: Offline mode is on")
            }
            (0, _) => format!(
                "'{name}' not sent: {channel} takes none of its values, \
                 or the show's safe holds them back"
            ),
            (_, 0) => return Ok(()),
            (_, skipped) => format!(
                "'{name}' on {channel}: {skipped} value(s) left out (not \
                 on this channel, or safed)"
            ),
        };
        Err(format!("Recall Palette: {problem}"))
    }
}

/// Send one message to QLab. `label` names the step in the error.
pub async fn send_to_qlab(ip: &str, port: u16, msg: OscMessage, label: &str) -> Result<(), String> {
    let client = QLabClient::new(ip, port)
        .await
        .map_err(|e| format!("{label}: connect failed: {e}"))?;
    client
        .send_message(msg)
        .await
        .map_err(|e| format!("{label} failed: {e}"))
}

/// Send messages to Go.dot. `label` names the step in the error.
pub async fn send_to_godot(
    ip: &str,
    port: u16,
    msgs: &[OscMessage],
    label: &str,
) -> Result<(), String> {
    let client = GoDotClient::new(ip, port)
        .await
        .map_err(|e| format!("{label}: connect failed: {e}"))?;
    client
        .send_all(msgs)
        .await
        .map_err(|e| format!("{label} failed: {e}"))
}

/// Where the cue steps (QLab GO, Stop, Panic, …) go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CueingTarget {
    QLab { ip: String, port: u16 },
    GoDot { ip: String, port: u16 },
}

/// Carries out the steps in headless mode; what goes wrong is logged.
pub struct HeadlessActions {
    pub cue_manager: Arc<RwLock<CueManager>>,
    pub palette_manager: Arc<RwLock<PaletteManager>>,
    pub snapshot_engine: Arc<SnapshotEngine>,
    pub cueing: CueingTarget,
}

impl HeadlessActions {
    /// Carry out what arrives on `events`, on a thread of its own (the channel
    /// is a blocking one), until the macro engine is gone.
    pub fn spawn(self, events: std::sync::mpsc::Receiver<UiEvent>) {
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            while let Ok(event) = events.recv() {
                runtime.block_on(self.carry_out(event));
            }
        });
    }

    /// The recalls take their place in the order of GOs here, so that steps
    /// close together play in the macro's order. Whatever may take a while
    /// runs on a task of its own.
    async fn carry_out(&self, event: UiEvent) {
        let (cues, palettes) = (&self.cue_manager, &self.palette_manager);
        let engine = &self.snapshot_engine;
        match event {
            UiEvent::MacroFireGo => trigger_dispatch::fire_go(cues, palettes, engine).await,
            UiEvent::MacroFirePrev => trigger_dispatch::fire_prev(cues, palettes, engine).await,
            UiEvent::MacroRecallSnapshot { snapshot_id } => {
                let recalled =
                    recall_snapshot(Some(engine.clone()), cues, palettes, snapshot_id).await;
                if let Err(e) = recalled {
                    warn!("{e}");
                }
            }
            UiEvent::MacroRecallPalette {
                palette_id,
                channel,
            } => {
                let recall =
                    PaletteRecall::claim(Some(engine.clone()), &*palettes.read().await, palette_id);
                tokio::spawn(async move {
                    let done = match recall {
                        Ok(recall) => recall.run(&channel).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = done {
                        warn!("{e}");
                    }
                });
            }
            UiEvent::MacroQLabSend {
                addr,
                string_arg,
                label,
            } => {
                let cueing = self.cueing.clone();
                tokio::spawn(async move {
                    match send_cue_step(&cueing, addr, string_arg, &label).await {
                        Ok(()) => info!("Macro step {label} sent"),
                        Err(e) => warn!("Macro step {e}"),
                    }
                });
            }
            _ => {}
        }
    }
}

/// Send a cue step to QLab, or what it stands for to Go.dot (see
/// `godot_cue_builder::macro_step_messages`).
async fn send_cue_step(
    cueing: &CueingTarget,
    addr: String,
    string_arg: Option<String>,
    label: &str,
) -> Result<(), String> {
    match cueing {
        CueingTarget::QLab { ip, port } => {
            let args = string_arg.map(OscType::String).into_iter().collect();
            send_to_qlab(ip, *port, OscMessage { addr, args }, label).await
        }
        CueingTarget::GoDot { ip, port } => {
            let label = label.replacen("QLab", "Go.dot", 1);
            let msgs =
                crate::osc::godot_cue_builder::macro_step_messages(&addr, string_arg.as_deref())
                    .map_err(|sentence| format!("{label}: {sentence}"))?;
            send_to_godot(ip, *port, &msgs, &label).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::macro_engine::MacroEngine;
    use crate::console::macro_manager::MacroManager;
    use crate::model::config::ConsoleConfig;
    use crate::model::macro_def::{MacroDef, MacroStep, MacroStepKind};
    use crate::model::palette::ChannelPalette;
    use crate::model::parameter::{PaletteKind, ParameterAddress, ParameterPath, ParameterValue};
    use crate::model::snapshot::{
        ChannelScope, CueList, ScopeTemplate, Snapshot, SnapshotData, SnapshotKind,
    };
    use crate::model::state::ConsoleState;
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;
    use tokio::net::UdpSocket;

    /// The next message `socket` hears.
    async fn hear(socket: &UdpSocket) -> OscMessage {
        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf))
            .await
            .expect("nothing was sent")
            .unwrap();
        match rosc::decoder::decode_udp(&buf[..n]).unwrap().1 {
            rosc::OscPacket::Message(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// Input `n`'s fader at `db`, as a snapshot.
    fn fader_snapshot(n: u16, db: f32) -> Snapshot {
        let channel = ChannelId::Input(n);
        let mut data = SnapshotData::new();
        data.values.insert(
            ParameterAddress {
                channel: channel.clone(),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(db),
        );
        let scope = ScopeTemplate::new(
            "s".into(),
            vec![ChannelScope::new(
                channel,
                HashSet::from([ParameterPath::Fader]),
            )],
        );
        Snapshot::new(format!("In {n}"), scope, data, SnapshotKind::ApplyOnRecall)
    }

    /// Every kind of app step in a macro does headless what it does with the
    /// window (audit 2026-12-25, x-gaps-6).
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_carries_out_a_macros_app_steps() {
        let desk = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let qlab = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (sender, _rx) = crate::osc::client::OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            desk.local_addr().unwrap(),
            None,
        )
        .await
        .unwrap()
        .into_parts();
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let pace = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let mut cues = CueManager::new(CueList::default());
        for n in [1, 2] {
            let snapshot = fader_snapshot(n, -10.0);
            cues.cue_list
                .cues
                .push(Cue::new(f32::from(n), format!("Cue {n}")).with_snapshot_id(snapshot.id));
            cues.add_snapshot(snapshot);
        }
        let loose = fader_snapshot(3, -10.0);
        let loose_id = loose.id;
        cues.add_snapshot(loose);

        let palette = ChannelPalette::new(
            "Vox EQ".into(),
            ChannelId::Input(5),
            &[PaletteKind::Eq],
            HashMap::from([(ParameterPath::EqBandGain(1), ParameterValue::Float(6.0))]),
        );
        let palette_id = palette.id;
        let mut palettes = PaletteManager::new();
        palettes.palettes.insert(palette_id, palette);

        let cue_manager = Arc::new(RwLock::new(cues));
        let (tx, rx) = std::sync::mpsc::channel();
        HeadlessActions {
            cue_manager: cue_manager.clone(),
            palette_manager: Arc::new(RwLock::new(palettes)),
            snapshot_engine: Arc::new(SnapshotEngine::new(
                state.clone(),
                sender.clone(),
                pace.clone(),
            )),
            cueing: CueingTarget::QLab {
                ip: "127.0.0.1".into(),
                port: qlab.local_addr().unwrap().port(),
            },
        }
        .spawn(rx);
        let macros = MacroEngine::new(
            state.clone(),
            sender,
            Arc::new(RwLock::new(MacroManager::new())),
            tx,
            pace,
        );
        let run = |kind| {
            let steps = vec![MacroStep { kind, delay_ms: 0 }];
            let def = MacroDef::new("M".into(), steps);
            let macros = &macros;
            async move { assert_eq!(macros.execute(&def).await.steps_executed, 1) }
        };

        run(MacroStepKind::GoNextCue).await;
        assert_eq!(hear(&desk).await.addr, "/channel/1/fader");
        run(MacroStepKind::GoNextCue).await;
        assert_eq!(hear(&desk).await.addr, "/channel/2/fader");

        // Stepping back recalls cue 1 again, which sends only what differs.
        state.write().await.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::Fader,
            },
            ParameterValue::Float(0.0),
        );
        run(MacroStepKind::GoPreviousCue).await;
        assert_eq!(hear(&desk).await.addr, "/channel/1/fader");
        assert_eq!(cue_manager.read().await.current_cue_number(), Some(1.0));

        run(MacroStepKind::RecallSnapshot { id: loose_id }).await;
        assert_eq!(hear(&desk).await.addr, "/channel/3/fader");
        run(MacroStepKind::RecallPalette {
            id: palette_id,
            channel: ChannelId::Input(7),
        })
        .await;
        assert_eq!(hear(&desk).await.addr, "/channel/7/eq/0/gain");

        // A GO right after a palette plays after it.
        for _ in 0..20 {
            for (n, parameter) in [(2, ParameterPath::Fader), (7, ParameterPath::EqBandGain(1))] {
                let channel = ChannelId::Input(n);
                state.write().await.update(
                    ParameterAddress { channel, parameter },
                    ParameterValue::Float(0.0),
                );
            }
            cue_manager.write().await.fire_cue_number(1.0);
            let steps = [
                MacroStepKind::RecallPalette {
                    id: palette_id,
                    channel: ChannelId::Input(7),
                },
                MacroStepKind::GoNextCue,
            ]
            .map(|kind| MacroStep { kind, delay_ms: 0 });
            macros
                .execute(&MacroDef::new("M".into(), steps.into()))
                .await;
            assert_eq!(hear(&desk).await.addr, "/channel/7/eq/0/gain");
            assert_eq!(hear(&desk).await.addr, "/channel/2/fader");
        }

        run(MacroStepKind::QLabGoCue {
            cue_number: "12".into(),
        })
        .await;
        let heard = hear(&qlab).await;
        assert_eq!(heard.addr, "/go");
        assert_eq!(heard.args, vec![OscType::String("12".into())]);
    }
}
