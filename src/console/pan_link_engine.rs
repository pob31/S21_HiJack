//! Pan Link engine: propagates input-channel main pan changes to the
//! linked stereo aux send pans configured in `PanLinkBindings`.
//!
//! Triggered from the OSC inbound dispatch in `connection::process_message`
//! after the gang engine has had its turn. Skipped entirely while the
//! snapshot engine's dirty-suppression flag is active so memory recalls
//! (snapshots, cues) are never modified by pan link. What a macro writes
//! isn't inbound, so it never comes through here.
//!
//! Pan-link bindings are per-input. When the moved input is a member of
//! a smart-gang group that links pan (its own pan mode, not a section),
//! the engine *fans out* the aux writes to every sibling in that gang —
//! using each sibling's current main-pan value (which the gang engine
//! has already written) so Relative-mode gangs propagate correctly.
//! A sibling's auxes are those bound to the moved input and those bound
//! to the sibling itself.
//!
//! Stereo / mono filter: mix-output buses must be stereo to be
//! pan-linkable in Mode 2 / Mode 3 (iPad protocol active), since
//! that's where the bus mode is discoverable; one whose mode has not been
//! reported counts as stereo. In Mode 1 (GP OSC only)
//! the desk doesn't expose channel mode, so the auto-detection is
//! bypassed and every aux is allowed. The operator can override on a
//! per-aux basis via `PanLinkBindings.mono_overrides` — useful both
//! in Mode 1 (where there's no auto-detection) and in Mode 2/3 (to
//! disable pan-link for a specific stereo aux for any reason).
//!
//! Send-enable: the engine does NOT gate on `SendEnabled`. Writing
//! the aux send pan when the send is disabled keeps the aux pan
//! pre-staged so it's already in sync with the input main pan when
//! the operator next enables the send — otherwise the aux pan would
//! be whatever stale value it held while the send was off.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::debug;

use super::gang_manager::GangManager;
use crate::console::console_tx::ConsoleTx;
use crate::console::mirror_sync::Held;
use crate::model::channel::ChannelId;
use crate::model::config::ChannelMode;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::gang::{GangGroup, GangPanMode};
use crate::model::pan_link::PanLinkBindings;
use crate::model::parameter::{ParameterAddress, ParameterPath, ParameterSection, ParameterValue};
use crate::model::state::ConsoleState;
use crate::osc::client::OscSender;
use crate::osc::ipad_client::IpadSender;

/// Engine that turns input-channel pan moves into aux send pan moves
/// for every active `(input, aux)` binding.
pub struct PanLinkEngine {
    state: Arc<RwLock<ConsoleState>>,
    tx: ConsoleTx,
    bindings: Arc<RwLock<PanLinkBindings>>,
    dirty_tracker: Arc<RwLock<DirtyTracker>>,
    gang_manager: Arc<RwLock<GangManager>>,
}

impl PanLinkEngine {
    pub fn new(
        state: Arc<RwLock<ConsoleState>>,
        sender: OscSender,
        bindings: Arc<RwLock<PanLinkBindings>>,
        dirty_tracker: Arc<RwLock<DirtyTracker>>,
        gang_manager: Arc<RwLock<GangManager>>,
    ) -> Self {
        Self::from_tx(
            state,
            ConsoleTx::new(sender),
            bindings,
            dirty_tracker,
            gang_manager,
        )
    }

    /// Build on an existing console write path — see [`ConsoleTx::pad_only`].
    pub fn from_tx(
        state: Arc<RwLock<ConsoleState>>,
        tx: ConsoleTx,
        bindings: Arc<RwLock<PanLinkBindings>>,
        dirty_tracker: Arc<RwLock<DirtyTracker>>,
        gang_manager: Arc<RwLock<GangManager>>,
    ) -> Self {
        Self {
            state,
            tx,
            bindings,
            dirty_tracker,
            gang_manager,
        }
    }

    pub fn set_ipad_sender(&mut self, sender: Option<IpadSender>) {
        self.tx.set_pad_sender(sender);
    }

    /// Attach the shared sent-value log (echo screening on the iPad link).
    pub fn set_sent_log(&mut self, log: crate::console::console_tx::SentLog) {
        self.tx.set_sent_log(log);
    }

    /// Point the write path at the connected console's profile (Pad wire quirks).
    pub fn set_profile(&mut self, profile: Arc<crate::model::family::ConsoleProfile>) {
        self.tx.set_profile(profile);
    }

    /// Process an inbound parameter update. Only main pan on input
    /// channels is interesting; everything else is a no-op.
    ///
    /// A gang sibling follows its own main pan, so it is left out while `held.sync`
    /// doesn't vouch for that.
    pub async fn process_pan_update(
        &self,
        addr: &ParameterAddress,
        new_value: &ParameterValue,
        held: Held<'_>,
    ) {
        let writes = self.compute_pan_writes_with(addr, new_value, held).await;
        if !writes.is_empty() {
            // info-level so it's visible without enabling debug, but
            // doesn't fire on every parameter — only when we actually
            // have aux pan writes to push.
            tracing::info!(
                source = %addr,
                writes = writes.len(),
                "PanLink: propagating to aux send pan(s)",
            );
        }
        for (target, value) in writes {
            held.release(&target);
            self.send_to_console(&target, &value, held).await;
        }
    }

    /// Compute the list of `SendPan` writes that should fire for a given
    /// pan change. Pure-async (reads only), so unit tests can assert on
    /// the targets without needing to capture OSC sends.
    ///
    /// The list always starts with the moved input's own bindings (if
    /// any), then appends the same auxes and the sibling's own for every
    /// pan-shared gang sibling, using each sibling's *current* main-pan value rather
    /// than the moved input's. This matters for Relative-mode gangs
    /// where siblings shift by the same delta but end up at different
    /// absolute pans.
    async fn compute_pan_writes_with(
        &self,
        addr: &ParameterAddress,
        new_value: &ParameterValue,
        held: Held<'_>,
    ) -> Vec<(ParameterAddress, ParameterValue)> {
        let ChannelId::Input(input_n) = addr.channel else {
            return Vec::new();
        };
        if addr.parameter != ParameterPath::Pan {
            return Vec::new();
        }

        // Recall guard: never propagate while a memory recall is in flight.
        if self.dirty_tracker.read().await.is_suppressed() {
            debug!(input = input_n, "PanLink: skipped during recall");
            return Vec::new();
        }

        // Copy the bindings (a gang sibling may have some where the moved
        // input has none) plus the operator's mono-override set. The override
        // blocks pan-link for marked auxes regardless of console-reported mode.
        let bindings = self.bindings.read().await.clone();
        if bindings.active.is_empty() {
            return Vec::new();
        }
        let mono_overrides = &bindings.mono_overrides;
        let auxes = bindings.auxes_for(input_n);

        // Copy the gangs before taking the state lock, and never hold both:
        // the inbound path used to take them in the opposite order, and the
        // pair could deadlock with a queued writer on either (audit H4).
        let moved = ChannelId::Input(input_n);
        let (pan_gangs, sends_gangs): (Vec<GangGroup>, Vec<GangGroup>) = {
            let gm = self.gang_manager.read().await;
            let copy = |gangs: Vec<&GangGroup>| gangs.into_iter().cloned().collect();
            (
                copy(gm.find_gangs_for_channel_pan(&moved)),
                copy(gm.find_gangs_for_channel_and_section(&moved, &ParameterSection::Sends)),
            )
        };

        let state = self.state.read().await;
        let mix_modes = state.config.mix_output_modes.clone();
        let mix_types = state.config.mix_output_types.clone();

        // Build the (channel, pan_value, auxes) targets list. The moved input
        // is always first; gang siblings follow according to two rules:
        //
        //  1. **Pan-shared** siblings — the gang links the main pan
        //     (its pan mode is not Off), so each sibling's own main pan
        //     was just updated by the gang engine. Pan-link writes the
        //     sibling's `SendPan(X)` = sibling's main pan (read from
        //     state), so the aux follows the new main pan. That goes for
        //     the auxes bound to the sibling itself, too.
        //
        //  2. **Sends-shared** siblings — the gang shares aux send
        //     levels / pans across members. The sibling's main pan
        //     didn't move (pan isn't shared), but the gang's
        //     Sends rule says all members must hold the same send
        //     pan. Pan-link writes the sibling's `SendPan(X)` = A's
        //     new pan (Absolute mode). Relative-mode Sends gangs
        //     aren't fully respected — pan-link doesn't have A's old
        //     `SendPan(X)` to compute a per-sibling delta.
        //
        // Dedupe by sibling channel number so a sibling that appears
        // in both a pan-linked gang AND a Sends gang only generates
        // one write — the pan link wins because its rule is processed
        // first (and in Absolute mode the two rules agree anyway).
        let mut targets: Vec<(u16, ParameterValue, Vec<u16>)> =
            vec![(input_n, new_value.clone(), auxes.clone())];
        let mut seen: HashSet<u16> = HashSet::new();
        seen.insert(input_n);
        {
            // Pan-shared fan-out (sibling's own main pan).
            for gang in &pan_gangs {
                // The gang engine leaves a Reversed gang alone unless it's a pair.
                if gang.paused
                    || (gang.effective_pan_mode() == GangPanMode::Reversed
                        && gang.members.len() != 2)
                {
                    continue;
                }
                for sibling in gang.other_members(&ChannelId::Input(input_n)) {
                    let ChannelId::Input(sib_n) = sibling else {
                        continue;
                    };
                    if !seen.insert(*sib_n) {
                        continue;
                    }
                    let sib_addr = ParameterAddress {
                        channel: ChannelId::Input(*sib_n),
                        parameter: ParameterPath::Pan,
                    };
                    if !held.sync.is_trusted(&sib_addr) {
                        continue;
                    }
                    let sib_pan = state.get(&sib_addr).cloned();
                    if let Some(p) = sib_pan {
                        // Defensive clamp — see above.
                        let p = ParameterPath::Pan.clamp_value(p);
                        let own = bindings.auxes_for(*sib_n);
                        let both: BTreeSet<u16> = auxes.iter().copied().chain(own).collect();
                        targets.push((*sib_n, p, both.into_iter().collect()));
                    }
                    // If the sibling's main pan isn't in state yet,
                    // skip — we don't want to invent a value for an
                    // aux send that may not match the unknown main
                    // pan.
                }
            }

            // Sends-shared fan-out (sibling's send pan = A's new pan).
            // Relies on the routing-section guard already baked into
            // `find_gangs_for_channel_and_section` — same-channel-type
            // members only.
            let a_pan = ParameterPath::Pan.clamp_value(new_value.clone());
            for gang in &sends_gangs {
                if gang.paused {
                    continue;
                }
                for sibling in gang.other_members(&ChannelId::Input(input_n)) {
                    let ChannelId::Input(sib_n) = sibling else {
                        continue;
                    };
                    if !seen.insert(*sib_n) {
                        continue;
                    }
                    targets.push((*sib_n, a_pan.clone(), auxes.clone()));
                }
            }
        }

        // In Mode 1 (GP OSC only, no iPad sender attached) the channel
        // mode of mix-output buses isn't reported, so we can't tell
        // mono from stereo — assume stereo and let the operator decide
        // by binding (or not) in the Pan Link tab. Mode 2 / Mode 3
        // (iPad protocol active) still enforces the stereo filter, for
        // the buses whose mode the console has reported.
        let assume_all_stereo = !self.tx.has_pad();

        let mut writes: Vec<(ParameterAddress, ParameterValue)> = Vec::new();
        for (ch_n, pan_value, auxes) in targets {
            for aux in auxes {
                // Operator's manual mono-mark always wins.
                if mono_overrides.contains(&aux) {
                    continue;
                }
                let idx0 = aux.checked_sub(1).map(|i| i as usize);
                let is_aux_bus = idx0.and_then(|i| mix_types.get(i)).copied().unwrap_or(true);
                if !is_aux_bus {
                    continue;
                }
                let is_stereo = assume_all_stereo
                    || idx0
                        .and_then(|i| mix_modes.get(i))
                        .map(|m| *m == ChannelMode::Stereo)
                        .unwrap_or(true);
                if !is_stereo {
                    continue;
                }

                // No `SendEnabled` gate: if we only wrote when the send
                // was active, the bound aux's pan would be stale at
                // the moment the operator next enables that send. The
                // cost of always writing is negligible (one extra OSC
                // message per inactive aux per pan move), and it
                // keeps the bound auxes' pans in lockstep with the
                // input main pan at all times.

                let target = ParameterAddress {
                    channel: ChannelId::Input(ch_n),
                    parameter: ParameterPath::SendPan(aux),
                };
                writes.push((target, pan_value.clone()));
            }
        }
        writes
    }

    #[cfg(test)]
    async fn compute_pan_writes(
        &self,
        addr: &ParameterAddress,
        new_value: &ParameterValue,
    ) -> Vec<(ParameterAddress, ParameterValue)> {
        let sync = crate::console::mirror_sync::MirrorSync::default();
        let held = Held {
            sync: &sync,
            automation: None,
            changed: None,
        };
        self.compute_pan_writes_with(addr, new_value, held).await
    }

    async fn send_to_console(
        &self,
        addr: &ParameterAddress,
        value: &ParameterValue,
        held: Held<'_>,
    ) {
        // Gate the optimistic mirror update on success so a failed send
        // doesn't leave the mirror ahead of the desk.
        let sent = self.tx.send_parameter_logged("PanLink", addr, value).await;
        // Optimistically reflect our own send into the mirror — the desk doesn't
        // echo OSC-set values back (mirrors the gang engine's mirror update).
        if sent {
            let old = self.state.write().await.update(addr.clone(), value.clone());
            held.note_set(addr, old.as_ref(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::ConsoleConfig;
    use std::net::SocketAddr;

    fn make_engine() -> PanLinkEngine {
        let mut config = ConsoleConfig::default();
        config.input_channel_count = 8;
        config.aux_output_count = 8;
        config.mix_output_types = vec![true; 8];
        config.mix_output_modes = vec![ChannelMode::Stereo; 8];
        let state = Arc::new(RwLock::new(ConsoleState::new(config)));
        let bindings = Arc::new(RwLock::new(PanLinkBindings::default()));
        let dirty = Arc::new(RwLock::new(DirtyTracker::new()));
        let gang_mgr = Arc::new(RwLock::new(GangManager::new()));

        let addr: SocketAddr = "127.0.0.1:9001".parse().unwrap();
        let std_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        std_socket.set_nonblocking(true).unwrap();
        let socket = std::sync::Arc::new(tokio::net::UdpSocket::from_std(std_socket).unwrap());
        let sender = OscSender::new(socket, addr);

        PanLinkEngine::new(state, sender, bindings, dirty, gang_mgr)
    }

    fn pan_addr(ch: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter: ParameterPath::Pan,
        }
    }

    fn send_pan_addr(ch: u16, aux: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter: ParameterPath::SendPan(aux),
        }
    }

    #[tokio::test]
    async fn no_writes_when_no_bindings() {
        let engine = make_engine();
        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn writes_only_for_bound_input_when_no_gang() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    #[tokio::test]
    async fn fans_out_to_pan_shared_gang_siblings() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);

        let group = GangGroup::new(
            "Vox".into(),
            vec![
                ChannelId::Input(1),
                ChannelId::Input(2),
                ChannelId::Input(3),
            ],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        engine.gang_manager.write().await.add_group(group);

        // Seed each input's main pan in state — simulates the gang
        // engine having just propagated. Sibling 2 is at +0.5 (matches
        // A in absolute mode); sibling 3 is at -0.2 (would match A in
        // a hypothetical relative-mode shift).
        {
            let mut s = engine.state.write().await;
            s.update(pan_addr(1), ParameterValue::Float(0.5));
            s.update(pan_addr(2), ParameterValue::Float(0.5));
            s.update(pan_addr(3), ParameterValue::Float(-0.2));
        }

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;

        // Three writes — one per ganged input — all targeting aux 5.
        assert_eq!(writes.len(), 3);
        let by_channel: std::collections::HashMap<ChannelId, &ParameterValue> =
            writes.iter().map(|(a, v)| (a.channel.clone(), v)).collect();
        assert!(matches!(
            by_channel.get(&ChannelId::Input(1)),
            Some(ParameterValue::Float(v)) if (*v - 0.5).abs() < f32::EPSILON
        ));
        assert!(matches!(
            by_channel.get(&ChannelId::Input(2)),
            Some(ParameterValue::Float(v)) if (*v - 0.5).abs() < f32::EPSILON
        ));
        // Sibling 3's value comes from state, NOT from new_value — this
        // is what makes Relative-mode gangs work correctly.
        assert!(matches!(
            by_channel.get(&ChannelId::Input(3)),
            Some(ParameterValue::Float(v)) if (*v - (-0.2)).abs() < f32::EPSILON
        ));
    }

    #[tokio::test]
    async fn does_not_fan_out_when_gang_paused() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);

        let mut group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        group.paused = true;
        engine.gang_manager.write().await.add_group(group);
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(0.5));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    #[tokio::test]
    async fn does_not_fan_out_when_fader_mute_pan_not_linked() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);

        // Gang exists and is enabled, but only links Eq — pan is NOT
        // shared, so the fan-out should not fire.
        let group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::Eq]),
        );
        engine.gang_manager.write().await.add_group(group);
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(0.5));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    /// The gang's pan mode decides whether siblings follow, whatever sections
    /// it links.
    #[tokio::test]
    async fn the_gangs_pan_mode_decides_the_fan_out() {
        for (section, mode, follows) in [
            (ParameterSection::FaderMutePan, GangPanMode::Off, false),
            (ParameterSection::Eq, GangPanMode::On, true),
            (ParameterSection::Eq, GangPanMode::Reversed, true),
        ] {
            let engine = make_engine();
            engine.bindings.write().await.set_active(1, 5, true);
            let mut group = GangGroup::new(
                "Vox".into(),
                vec![ChannelId::Input(1), ChannelId::Input(2)],
                HashSet::from([section]),
            );
            group.pan_mode = Some(mode);
            engine.gang_manager.write().await.add_group(group);
            engine
                .state
                .write()
                .await
                .update(pan_addr(2), ParameterValue::Float(-0.5));

            let writes = engine
                .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
                .await;
            let sibling = writes.iter().find(|(a, _)| *a == send_pan_addr(2, 5));
            assert_eq!(
                sibling.map(|(_, v)| v),
                follows.then_some(&ParameterValue::Float(-0.5)),
                "pan {mode:?}"
            );
        }
    }

    /// A sibling moved by the gang takes its own bound auxes along, also when
    /// the input the operator moved has none.
    #[tokio::test]
    async fn a_siblings_own_bindings_follow_its_pan() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(2, 6, true);
        engine.gang_manager.write().await.add_group(GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        ));
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(0.3));
        let (pan, to) = (pan_addr(1), ParameterValue::Float(0.5));
        let moved = || engine.compute_pan_writes(&pan, &to);

        let on_sibling = |aux| (send_pan_addr(2, aux), ParameterValue::Float(0.3));
        assert_eq!(moved().await, vec![on_sibling(6)]);

        engine.bindings.write().await.set_active(1, 5, true);
        assert_eq!(
            moved().await,
            vec![
                (send_pan_addr(1, 5), ParameterValue::Float(0.5)),
                on_sibling(5),
                on_sibling(6),
            ]
        );
    }

    #[tokio::test]
    async fn dedupes_sibling_in_multiple_gangs() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);

        // Two overlapping gangs: both contain inputs 1 and 2 and link
        // FaderMutePan. Sibling 2 should only be written once.
        let g1 = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        let g2 = GangGroup::new(
            "Bgv".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        {
            let mut gm = engine.gang_manager.write().await;
            gm.add_group(g1);
            gm.add_group(g2);
        }
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(0.5));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        // Two writes only: input 1 and input 2.
        assert_eq!(writes.len(), 2);
    }

    #[tokio::test]
    async fn skips_during_recall_suppression() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        let _suppressed = engine.dirty_tracker.write().await.suppress();

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn skips_when_aux_is_mono_in_ipad_mode() {
        // Mode 2 / Mode 3 (iPad protocol active) honours the stereo
        // filter — mono auxes are skipped.
        let mut engine = make_engine();
        attach_dummy_ipad_sender(&mut engine).await;
        engine.state.write().await.config.mix_output_modes[4] = ChannelMode::Mono;
        engine.bindings.write().await.set_active(1, 5, true);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert!(writes.is_empty());
    }

    /// Audit console-link-4: with the iPad port silent and no modes in the
    /// show, pan link skipped every aux without a word.
    #[tokio::test]
    async fn an_aux_with_no_reported_mode_counts_as_stereo() {
        let mut engine = make_engine();
        attach_dummy_ipad_sender(&mut engine).await;
        engine.state.write().await.config.mix_output_modes = Vec::new();
        engine.bindings.write().await.set_active(1, 5, true);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    #[tokio::test]
    async fn allows_mono_aux_in_gp_osc_mode() {
        // Mode 1 (no iPad sender attached) skips the stereo filter so
        // pan-link can be set up against any aux — GP OSC doesn't
        // expose channel mode and we'd otherwise refuse every aux.
        let engine = make_engine();
        engine.state.write().await.config.mix_output_modes[4] = ChannelMode::Mono;
        engine.bindings.write().await.set_active(1, 5, true);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    /// Spin up an iPad sender pointing at a dummy local address and
    /// attach it to the engine so the stereo filter activates.
    async fn attach_dummy_ipad_sender(engine: &mut PanLinkEngine) {
        let ipad_client = crate::osc::ipad_client::IpadClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (ipad_sender, _ipad_rx) = ipad_client.into_parts();
        engine.set_ipad_sender(Some(ipad_sender));
    }

    #[tokio::test]
    async fn writes_even_when_send_disabled() {
        // Pre-staging the aux pan while the send is off keeps the
        // bound aux in sync for when the operator next enables the
        // send. The engine deliberately does NOT gate on SendEnabled.
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        engine.state.write().await.update(
            ParameterAddress {
                channel: ChannelId::Input(1),
                parameter: ParameterPath::SendEnabled(5),
            },
            ParameterValue::Bool(false),
        );

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, send_pan_addr(1, 5));
    }

    #[tokio::test]
    async fn mono_override_blocks_link() {
        // Even in GP-OSC mode (no iPad sender attached) where the
        // stereo filter is bypassed, a manual mono-override blocks
        // pan-link for that aux.
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        engine.bindings.write().await.toggle_mono_override(5);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn mono_override_blocks_in_ipad_mode_even_for_stereo_aux() {
        // Mode 2 / Mode 3: aux is reported as stereo by the desk,
        // but the operator marked it mono via the override. Override
        // wins.
        let mut engine = make_engine();
        attach_dummy_ipad_sender(&mut engine).await;
        // Aux 5 → stereo per console.
        engine.state.write().await.config.mix_output_modes[4] = ChannelMode::Stereo;
        engine.bindings.write().await.set_active(1, 5, true);
        engine.bindings.write().await.toggle_mono_override(5);

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn out_of_range_sibling_state_is_clamped_in_writes() {
        // Defensive: state somehow holds an out-of-range pan for a
        // gang sibling (e.g. from before the gang clamp landed, or
        // from a malformed inbound). Pan-link's fan-out should still
        // emit a write inside [-1, +1] for that sibling.
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        let group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan]),
        );
        engine.gang_manager.write().await.add_group(group);
        // Pre-seed input 2's pan to an out-of-range +1.3.
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(1.3));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.5))
            .await;
        // Two writes: input 1 (the source) and input 2 (the sibling).
        assert_eq!(writes.len(), 2);
        let by_channel: std::collections::HashMap<ChannelId, &ParameterValue> =
            writes.iter().map(|(a, v)| (a.channel.clone(), v)).collect();
        assert!(matches!(
            by_channel.get(&ChannelId::Input(2)),
            Some(ParameterValue::Float(f)) if (*f - 1.0).abs() < 1e-3
        ));
    }

    #[tokio::test]
    async fn fans_out_to_sends_only_gang_using_source_pan() {
        // Sends-only gang: B's main pan does NOT track A's, but the
        // gang shares aux send pans across members. Pan-link should
        // therefore write B's SendPan(X) = A's pan, not B's own pan
        // (which is unrelated and unchanged).
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        let group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::Sends]),
        );
        engine.gang_manager.write().await.add_group(group);

        // Input 2's main pan is at -0.7 (totally unrelated to A).
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(-0.7));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.4))
            .await;
        assert_eq!(writes.len(), 2);
        let by_channel: std::collections::HashMap<ChannelId, &ParameterValue> =
            writes.iter().map(|(a, v)| (a.channel.clone(), v)).collect();
        // A's own write uses A's pan.
        assert!(matches!(
            by_channel.get(&ChannelId::Input(1)),
            Some(ParameterValue::Float(f)) if (*f - 0.4).abs() < 1e-3
        ));
        // B's write uses A's pan (NOT B's main pan -0.7) — Sends gang
        // semantics.
        assert!(matches!(
            by_channel.get(&ChannelId::Input(2)),
            Some(ParameterValue::Float(f)) if (*f - 0.4).abs() < 1e-3
        ));
    }

    #[tokio::test]
    async fn fader_mute_pan_wins_over_sends_when_both_share() {
        // Gang shares both FaderMutePan and Sends. The FaderMutePan
        // rule is processed first and dedupe stops the Sends rule
        // from re-emitting for the same sibling. In Absolute mode
        // both rules agree, so this just verifies one write per
        // sibling rather than two.
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        let group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::FaderMutePan, ParameterSection::Sends]),
        );
        engine.gang_manager.write().await.add_group(group);
        // Sibling B's main pan was just updated by the gang engine
        // to A's new pan (Absolute mode FaderMutePan).
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(0.4));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.4))
            .await;
        // Two writes total — A and B exactly once each.
        assert_eq!(writes.len(), 2);
        let by_channel: std::collections::HashMap<ChannelId, &ParameterValue> =
            writes.iter().map(|(a, v)| (a.channel.clone(), v)).collect();
        assert!(matches!(
            by_channel.get(&ChannelId::Input(2)),
            Some(ParameterValue::Float(f)) if (*f - 0.4).abs() < 1e-3
        ));
    }

    #[tokio::test]
    async fn does_not_fan_out_to_sends_gang_when_paused() {
        let engine = make_engine();
        engine.bindings.write().await.set_active(1, 5, true);
        let mut group = GangGroup::new(
            "Vox".into(),
            vec![ChannelId::Input(1), ChannelId::Input(2)],
            HashSet::from([ParameterSection::Sends]),
        );
        group.paused = true;
        engine.gang_manager.write().await.add_group(group);
        engine
            .state
            .write()
            .await
            .update(pan_addr(2), ParameterValue::Float(-0.7));

        let writes = engine
            .compute_pan_writes(&pan_addr(1), &ParameterValue::Float(0.4))
            .await;
        // Only the source's own write — no fan-out from the paused gang.
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0.channel, ChannelId::Input(1));
    }
}
