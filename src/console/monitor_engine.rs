use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{RwLock, broadcast};
use tracing::{debug, info};

use crate::console::console_tx::ConsoleTx;
use crate::logging::warn_throttled;
use crate::model::channel::ChannelId;
use crate::model::monitor::{ClientEndpoint, MonitorClient};
use crate::model::parameter::{FADER_INF_DB, ParameterAddress, ParameterPath, ParameterValue};
use crate::model::state::ConsoleState;
use crate::osc::client::OscSender;
use crate::osc::ipad_client::IpadSender;
use crate::osc::monitor_server::MonitorCommand;

use super::monitor_event::{ClientStateSnapshot, MonitorStateEvent};
use super::monitor_manager::MonitorManager;

/// Which send parameter is being changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendParam {
    Level,
    Pan,
    On,
}

/// How long after a client's last refused move its true state is pushed. The
/// Android app ignores what arrives within 300 ms of a touch.
const REFUSED_QUIET: std::time::Duration = std::time::Duration::from_millis(400);

/// Processes monitoring client commands: validates permissions, forwards to
/// the console, and publishes transport-neutral [`MonitorStateEvent`]s for the
/// client-facing transports (the UDP fan-out today, WebSocket later) to deliver.
pub struct MonitorEngine {
    state: Arc<RwLock<ConsoleState>>,
    tx: ConsoleTx,
    /// Publishes server→client output; subscribed by the UDP fan-out task and
    /// (later) each WebSocket connection. See [`super::monitor_event`].
    events: broadcast::Sender<MonitorStateEvent>,
    /// The last change a client made to each send `(input, aux)`, so the
    /// poll doesn't push it back to that client (audit A5).
    own_changes: std::sync::Mutex<HashMap<(u16, u16), OwnChange>>,
    /// Sends (input, aux) and aux masters (`None`, aux) a client tried to move
    /// in Offline mode, and when last. Their true state is pushed once it has
    /// let go ([`REFUSED_QUIET`]), or it would go on from a level the desk
    /// never got.
    refused: std::sync::Mutex<HashMap<(Option<u16>, u16), std::time::Instant>>,
    /// When each client last got a full snapshot and the auxes and inputs in
    /// it, so a heartbeat only brings one every [`HEARTBEAT_RESYNC`] or once
    /// the profile's channels or their order have changed (audit A5).
    snapshots: std::sync::Mutex<HashMap<ClientEndpoint, (std::time::Instant, Vec<u16>, Vec<u16>)>>,
    /// Whether the desk was live at the last poll.
    last_link: std::sync::Mutex<Option<bool>>,
    /// The input and aux names last pushed.
    last_names: std::sync::Mutex<HashMap<ChannelId, String>>,
}

/// A client's own change to one field of a send.
#[derive(Clone, Debug)]
struct OwnChange {
    source: ClientEndpoint,
    param: SendParam,
    value: ParameterValue,
    at: std::time::Instant,
}

/// How long a client's own send change is kept from being pushed back to it.
const OWN_CHANGE_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

/// How often a heartbeat (a repeated `Connect`) brings a full snapshot. Every
/// heartbeat used to, every 10 s; a phone that missed an update (UDP) is still
/// put right within a minute.
const HEARTBEAT_RESYNC: std::time::Duration = std::time::Duration::from_secs(60);

/// The inputs a client sees, in its profile's order.
fn visible_inputs(client: &MonitorClient, state: &ConsoleState) -> Vec<u16> {
    if client.visible_inputs.is_empty() {
        // All the desk's inputs (not a fixed 60: audit M15).
        (1..=state.config.input_channel_count).collect()
    } else {
        client.visible_inputs.clone()
    }
}

impl MonitorEngine {
    pub fn new(
        state: Arc<RwLock<ConsoleState>>,
        sender: OscSender,
        events: broadcast::Sender<MonitorStateEvent>,
    ) -> Self {
        Self::from_tx(state, ConsoleTx::new(sender), events)
    }

    /// Build on an existing console write path — see [`ConsoleTx::pad_only`].
    pub fn from_tx(
        state: Arc<RwLock<ConsoleState>>,
        tx: ConsoleTx,
        events: broadcast::Sender<MonitorStateEvent>,
    ) -> Self {
        Self {
            state,
            tx,
            events,
            own_changes: Default::default(),
            refused: Default::default(),
            snapshots: Default::default(),
            last_link: Default::default(),
            last_names: Default::default(),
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

    /// Publish a server→client event to all transports. Best-effort: a send
    /// error just means there are currently no subscribers.
    fn publish(&self, event: MonitorStateEvent) {
        let _ = self.events.send(event);
    }

    /// Handle a single monitor command.
    pub async fn handle_command(&self, cmd: MonitorCommand, manager: &mut MonitorManager) {
        match cmd {
            MonitorCommand::Connect {
                client_name,
                endpoint,
            } => {
                if manager.find_by_name(&client_name).is_none() {
                    warn_throttled!(name = %client_name, "Monitor connect: unknown client");
                    self.publish(MonitorStateEvent::UnknownClient {
                        endpoint,
                        name: client_name,
                    });
                    return;
                }
                // Each heartbeat is a Connect: only a new connection is news
                // (audit M13: this logged at info every 10 s per phone).
                let was_connected =
                    manager
                        .find_by_name(&client_name)
                        .is_some_and(|c| match endpoint {
                            ClientEndpoint::Udp(addr) => c.live_phones().any(|a| a == addr),
                            ClientEndpoint::Ws(_) => {
                                c.is_connected() && c.endpoint == Some(endpoint)
                            }
                        });
                manager.update_last_seen(&client_name, endpoint);
                if was_connected {
                    debug!(name = %client_name, ?endpoint, "Monitor client heartbeat");
                } else {
                    info!(name = %client_name, ?endpoint, "Monitor client connected");
                }

                // Full permitted state for a new connection; for a heartbeat
                // only now and then, or if its channels changed (audit A5).
                let Some(client) = manager.find_by_name(&client_name).cloned() else {
                    return;
                };
                let inputs = visible_inputs(&client, &*self.state.read().await);
                let resync_due = self
                    .snapshots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&endpoint)
                    .is_none_or(|(at, sent_auxes, sent_inputs)| {
                        at.elapsed() >= HEARTBEAT_RESYNC
                            || *sent_auxes != client.permitted_auxes
                            || *sent_inputs != inputs
                    });
                if !was_connected || resync_due {
                    self.publish_client_state(&client, endpoint).await;
                }
            }
            MonitorCommand::RequestState {
                client_name,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                if let Some(client) = manager.find_by_name(&client_name) {
                    let client = client.clone();
                    self.publish_client_state(&client, endpoint).await;
                } else {
                    warn_throttled!(name = %client_name, "Monitor state: unknown client");
                }
            }
            MonitorCommand::SetSendLevel {
                client_name,
                input_ch,
                aux_ch,
                value,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                self.handle_send_change(
                    &client_name,
                    input_ch,
                    aux_ch,
                    SendParam::Level,
                    ParameterValue::Float(value),
                    endpoint,
                    manager,
                )
                .await;
            }
            MonitorCommand::SetSendPan {
                client_name,
                input_ch,
                aux_ch,
                value,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                self.handle_send_change(
                    &client_name,
                    input_ch,
                    aux_ch,
                    SendParam::Pan,
                    ParameterValue::Float(value),
                    endpoint,
                    manager,
                )
                .await;
            }
            MonitorCommand::SetSendOn {
                client_name,
                input_ch,
                aux_ch,
                on,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                self.handle_send_change(
                    &client_name,
                    input_ch,
                    aux_ch,
                    SendParam::On,
                    ParameterValue::Bool(on),
                    endpoint,
                    manager,
                )
                .await;
            }
            MonitorCommand::SetAuxFader {
                client_name,
                aux_ch,
                value,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                self.handle_aux_change(
                    &client_name,
                    aux_ch,
                    "fader",
                    ParameterValue::Float(value),
                    manager,
                )
                .await;
            }
            MonitorCommand::SetAuxMute {
                client_name,
                aux_ch,
                mute,
                endpoint,
            } => {
                manager.update_last_seen(&client_name, endpoint);
                self.handle_aux_change(
                    &client_name,
                    aux_ch,
                    "mute",
                    ParameterValue::Bool(mute),
                    manager,
                )
                .await;
            }
            MonitorCommand::Discover { endpoint } => {
                let state = self.state.read().await;
                let name = if state.config.console_name.is_empty() {
                    "S21_HiJack".to_string()
                } else {
                    state.config.console_name.clone()
                };
                drop(state);
                self.publish(MonitorStateEvent::Discovered {
                    endpoint,
                    console_name: name,
                });
                info!(?endpoint, "Monitor discovery reply queued");
            }
            MonitorCommand::QueryConsoleStatus { endpoint } => {
                // A live link, as the web Welcome reports it. Every caller
                // used to pass `true` (audit, missed Low).
                let connected = self.desk_live(&*self.state.read().await);
                self.publish(MonitorStateEvent::ConsoleStatus {
                    endpoint,
                    connected,
                });
            }
            MonitorCommand::QueryClientCount { endpoint } => {
                let count = manager.connected_count() as i32;
                self.publish(MonitorStateEvent::ClientCount { endpoint, count });
            }
        }
    }

    /// Handle an aux output parameter change (fader or mute).
    async fn handle_aux_change(
        &self,
        client_name: &str,
        aux_ch: u16,
        param: &str,
        value: ParameterValue,
        manager: &MonitorManager,
    ) {
        if !value.is_finite() {
            warn_throttled!(name = %client_name, aux_ch, "Monitor aux: non-finite value refused");
            return;
        }
        if !self.desk_has(None, aux_ch).await {
            warn_throttled!(name = %client_name, aux_ch, "Monitor aux: no such aux on the desk");
            return;
        }
        let client = match manager.find_by_name(client_name) {
            Some(c) => c,
            None => {
                warn_throttled!(name = %client_name, "Monitor aux: unknown client");
                return;
            }
        };
        // Aux fader/mute changes only involve an aux channel — there is no
        // input channel, so check `permitted_auxes` directly rather than
        // going through `is_permitted`, which would also test `visible_inputs`.
        if !client.permitted_auxes.contains(&aux_ch) {
            warn_throttled!(name = %client_name, aux_ch, "Monitor aux: not permitted");
            return;
        }

        let addr = match param {
            "fader" => ParameterAddress {
                channel: ChannelId::Aux(aux_ch),
                parameter: ParameterPath::Fader,
            },
            "mute" => ParameterAddress {
                channel: ChannelId::Aux(aux_ch),
                parameter: ParameterPath::Mute,
            },
            _ => return,
        };

        // Optimistic mirror update *before* the send, so the 20Hz
        // poll-and-push loop pushing to other clients sees the operator's
        // intent without waiting for the network round-trip. UDP sendto
        // rarely fails in practice; on failure the next echo from the
        // console (or another operator action) heals any discrepancy.
        // Not in Offline mode, where the desk won't get it.
        if self.tx.is_offline() {
            self.note_refused(None, aux_ch);
            return;
        }
        self.state.write().await.update(addr.clone(), value.clone());

        // Forward to console via GP OSC (with iPad fallback)
        self.tx
            .send_parameter_logged("Monitor aux", &addr, &value)
            .await;
    }

    /// Whether moves reach the desk: the link is live and not in offline mode.
    fn desk_live(&self, state: &ConsoleState) -> bool {
        state.health.is_live() && !self.tx.is_offline()
    }

    /// Whether the desk has this input (if given) and aux. A profile with an
    /// empty `visible_inputs` may name any input, and one past the desk's
    /// count used to go into the mirror and out to the console regardless
    /// (audit M15).
    async fn desk_has(&self, input: Option<u16>, aux: u16) -> bool {
        let config = &self.state.read().await.config;
        input.is_none_or(|i| ChannelId::Input(i).is_within_bounds(config))
            && ChannelId::Aux(aux).is_within_bounds(config)
    }

    /// Process a send parameter change from `source`: validate, forward, echo.
    #[allow(clippy::too_many_arguments)]
    async fn handle_send_change(
        &self,
        client_name: &str,
        input_ch: u16,
        aux_ch: u16,
        param: SendParam,
        value: ParameterValue,
        source: ClientEndpoint,
        manager: &MonitorManager,
    ) {
        // NaN or ±inf from a phone (OSC) or a browser (JSON `1e39` parses as
        // an infinite f32) would otherwise land in the mirror before the send
        // is refused (audit H3).
        if !value.is_finite() {
            warn_throttled!(name = %client_name, input_ch, aux_ch, "Monitor send change: non-finite value refused");
            return;
        }
        if !self.desk_has(Some(input_ch), aux_ch).await {
            warn_throttled!(name = %client_name, input_ch, aux_ch, "Monitor send change: no such input or aux on the desk");
            return;
        }
        match manager.find_by_name(client_name) {
            Some(c) => {
                if !c.is_permitted(input_ch, aux_ch) {
                    warn_throttled!(
                        name = %client_name, input_ch, aux_ch,
                        "Monitor send change: permission denied"
                    );
                    return;
                }
            }
            None => {
                warn_throttled!(name = %client_name, "Monitor send change: unknown client");
                return;
            }
        }

        // Forward to console.
        let forwarded = self
            .forward_send_change(input_ch, aux_ch, param, &value)
            .await;

        if forwarded {
            debug!(
                name = %client_name, input_ch, aux_ch, ?param,
                "Monitor: forwarded send change to console"
            );

            // Echo to other connected clients with overlapping aux permissions.
            // The fan-out/WS subscribers apply the per-client permission filter
            // and skip the source endpoint.
            self.own_changes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    (input_ch, aux_ch),
                    OwnChange {
                        source,
                        param,
                        value: value.clone(),
                        at: std::time::Instant::now(),
                    },
                );
            self.publish(MonitorStateEvent::SendEcho {
                source,
                input: input_ch,
                aux: aux_ch,
                param,
                value,
            });
        }
    }

    /// Build and publish the full permitted-state snapshot for a client
    /// (reply to `Connect`/`RequestState`), for the one that asked: several
    /// phones and web pages may share a profile.
    async fn publish_client_state(&self, client: &MonitorClient, endpoint: ClientEndpoint) {
        let state = self.state.read().await;
        let inputs = visible_inputs(client, &state);
        self.snapshots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                endpoint,
                (
                    std::time::Instant::now(),
                    client.permitted_auxes.clone(),
                    inputs.clone(),
                ),
            );

        let mut sends = Vec::new();
        for &input in &inputs {
            for &aux in &client.permitted_auxes {
                let level = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendLevel(aux),
                    })
                    .and_then(|v| v.as_float())
                    // Not mirrored yet: report off, never unity. Clients drag
                    // relative to this value (audit R0).
                    .unwrap_or(FADER_INF_DB);

                let pan = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendPan(aux),
                    })
                    .and_then(|v| v.as_float())
                    .unwrap_or(0.0);

                let on = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendEnabled(aux),
                    })
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                sends.push((input, aux, level, pan, on));
            }
        }

        // Channel names for inputs and permitted auxes (only those that have one).
        let mut input_names = Vec::new();
        for &input in &inputs {
            if let Some(ParameterValue::String(s)) = state.get(&ParameterAddress {
                channel: ChannelId::Input(input),
                parameter: ParameterPath::Name,
            }) {
                input_names.push((input, s.clone()));
            }
        }
        let mut aux_names = Vec::new();
        for &aux in &client.permitted_auxes {
            if let Some(ParameterValue::String(s)) = state.get(&ParameterAddress {
                channel: ChannelId::Aux(aux),
                parameter: ParameterPath::Name,
            }) {
                aux_names.push((aux, s.clone()));
            }
        }

        // Aux fader/mute for each permitted aux.
        let mut aux_strips = Vec::new();
        for &aux in &client.permitted_auxes {
            let fader = state
                .get(&ParameterAddress {
                    channel: ChannelId::Aux(aux),
                    parameter: ParameterPath::Fader,
                })
                .and_then(|v| v.as_float())
                .unwrap_or(FADER_INF_DB);
            let mute = state
                .get(&ParameterAddress {
                    channel: ChannelId::Aux(aux),
                    parameter: ParameterPath::Mute,
                })
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            aux_strips.push((aux, fader, mute));
        }
        drop(state);

        let send_count = sends.len();
        self.publish(MonitorStateEvent::ClientState {
            endpoint,
            snapshot: ClientStateSnapshot {
                sends,
                input_names,
                aux_names,
                aux_strips,
            },
        });

        debug!(
            name = %client.name,
            send_count,
            "Published full state to monitor client"
        );
    }

    /// Forward a send parameter change to the console via GP OSC (or iPad fallback).
    ///
    /// Optimistically updates the state mirror *before* the network send so
    /// concurrent readers (notably the 20Hz poll-and-push) reflect the
    /// operator's intent immediately. The bool return indicates whether
    /// the send-to-console actually succeeded — used to gate the immediate
    /// echo to other clients (other clients still see the change via the
    /// poll-and-push within 50 ms, even if the immediate echo is skipped).
    async fn forward_send_change(
        &self,
        input_ch: u16,
        aux_ch: u16,
        param: SendParam,
        value: &ParameterValue,
    ) -> bool {
        let parameter = match param {
            SendParam::Level => ParameterPath::SendLevel(aux_ch),
            SendParam::Pan => ParameterPath::SendPan(aux_ch),
            SendParam::On => ParameterPath::SendEnabled(aux_ch),
        };
        let addr = ParameterAddress {
            channel: ChannelId::Input(input_ch),
            parameter,
        };

        // Offline: the desk won't get it, so the mirror must not take it.
        if self.tx.is_offline() {
            self.note_refused(Some(input_ch), aux_ch);
            return false;
        }
        // Optimistic mirror update — see contract comment above.
        self.state.write().await.update(addr.clone(), value.clone());

        // GP OSC first, iPad fallback
        self.tx.send_parameter_logged("Monitor", &addr, value).await
    }

    /// The client to leave out of a state push for send `key`: the one whose
    /// change it is, if it made it within [`OWN_CHANGE_WINDOW`] and it is the
    /// only difference from the last push. It would get back the value under
    /// its finger (audit A5). Any other push goes to everyone and forgets the
    /// change, so a later move back to the same value still reaches it.
    fn own_change_only(
        &self,
        key: (u16, u16),
        old: Option<&(f32, f32, bool)>,
        new: (f32, f32, bool),
    ) -> Option<ClientEndpoint> {
        let mut own = self.own_changes.lock().unwrap_or_else(|e| e.into_inner());
        let change = own.get(&key)?;
        let (level, pan, on) = new;
        let only_theirs = old.is_some_and(|&(old_level, old_pan, old_on)| match change.param {
            SendParam::Level => {
                pan == old_pan && on == old_on && change.value.as_float() == Some(level)
            }
            SendParam::Pan => {
                level == old_level && on == old_on && change.value.as_float() == Some(pan)
            }
            SendParam::On => {
                level == old_level && pan == old_pan && change.value.as_bool() == Some(on)
            }
        });
        if only_theirs && change.at.elapsed() < OWN_CHANGE_WINDOW {
            Some(change.source)
        } else {
            own.remove(&key);
            None
        }
    }

    fn note_refused(&self, input: Option<u16>, aux: u16) {
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((input, aux), std::time::Instant::now());
    }

    /// PRD 5.7 step 5: Poll ConsoleState for send + aux parameter changes and push updates.
    /// Uses a generation counter to skip scanning when nothing changed.
    /// Per-parameter rate limited to 20Hz via `last_push_times`.
    pub async fn poll_and_push_state_changes(
        &self,
        last_send_state: &mut HashMap<(u16, u16), (f32, f32, bool)>,
        last_aux_state: &mut HashMap<u16, (f32, bool)>,
        last_generation: &mut u64,
        last_push_times: &mut HashMap<(u16, u16), std::time::Instant>,
        last_aux_push_times: &mut HashMap<u16, std::time::Instant>,
        manager: &MonitorManager,
    ) {
        let state = self.state.read().await;

        // Neither the health nor offline mode moves the generation.
        let live = self.desk_live(&state);
        let was_live = self
            .last_link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(live);
        if was_live != Some(live) {
            self.publish(MonitorStateEvent::ConsoleLink { connected: live });
        }

        // Controls a client moved without effect count as changed.
        let mut corrections = false;
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(input, aux), at| {
                if at.elapsed() < REFUSED_QUIET {
                    return true;
                }
                // Not to be held back by the rate limit: this push isn't
                // repeated.
                match input {
                    Some(input) => {
                        last_send_state.remove(&(*input, *aux));
                        last_push_times.remove(&(*input, *aux));
                    }
                    None => {
                        last_aux_state.remove(aux);
                        last_aux_push_times.remove(aux);
                    }
                }
                corrections = true;
                false
            });

        // Skip entirely if nothing changed since the last complete poll.
        let current_gen = state.generation();
        if current_gen == *last_generation && !corrections {
            return;
        }

        let now = std::time::Instant::now();
        let min_interval = std::time::Duration::from_millis(50); // 20Hz per parameter
        // Set when the rate limit holds a change back for a later poll.
        let mut deferred = false;

        // Collect all auxes and inputs of interest from connected clients
        let mut auxes_of_interest = std::collections::HashSet::new();
        let mut inputs_of_interest = std::collections::HashSet::new();
        let mut has_all_inputs = false;

        for client in manager.clients.values() {
            if !client.is_connected() {
                continue;
            }
            for &aux in &client.permitted_auxes {
                auxes_of_interest.insert(aux);
            }
            if client.visible_inputs.is_empty() {
                has_all_inputs = true;
            } else {
                for &input in &client.visible_inputs {
                    inputs_of_interest.insert(input);
                }
            }
        }

        let inputs = if has_all_inputs {
            (1..=state.config.input_channel_count).collect()
        } else {
            inputs_of_interest
        };

        // Forget what no connected client sees: it isn't followed below, so a
        // client that returns after it changed would miss a change back.
        last_send_state
            .retain(|(input, aux), _| inputs.contains(input) && auxes_of_interest.contains(aux));
        last_aux_state.retain(|aux, _| auxes_of_interest.contains(aux));
        self.last_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|channel, _| match channel {
                ChannelId::Input(n) => inputs.contains(n),
                ChannelId::Aux(n) => auxes_of_interest.contains(n),
                _ => false,
            });

        if auxes_of_interest.is_empty() {
            *last_generation = current_gen;
            return;
        }

        for &input in &inputs {
            for &aux in &auxes_of_interest {
                let level = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendLevel(aux),
                    })
                    .and_then(|v| v.as_float())
                    // Not mirrored yet: report off, never unity. Clients drag
                    // relative to this value (audit R0).
                    .unwrap_or(FADER_INF_DB);

                let pan = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendPan(aux),
                    })
                    .and_then(|v| v.as_float())
                    .unwrap_or(0.0);

                let on = state
                    .get(&ParameterAddress {
                        channel: ChannelId::Input(input),
                        parameter: ParameterPath::SendEnabled(aux),
                    })
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let key = (input, aux);
                let new_state = (level, pan, on);

                if let Some(old) = last_send_state.get(&key) {
                    if *old == new_state {
                        continue; // No change
                    }
                }

                // Per-parameter 20Hz rate limit
                if let Some(last_push) = last_push_times.get(&key) {
                    if now.duration_since(*last_push) < min_interval {
                        deferred = true;
                        continue;
                    }
                }

                // State changed — publish once; the transports fan it out to
                // each permitted+visible client, less the one whose own
                // change this is, if nothing else changed (audit A5).
                let skip = self.own_change_only(key, last_send_state.get(&key), new_state);
                last_send_state.insert(key, new_state);
                last_push_times.insert(key, now);

                self.publish(MonitorStateEvent::SendState {
                    input,
                    aux,
                    level,
                    pan,
                    on,
                    skip,
                });
            }
        }

        // Names. They used to reach clients only in a full snapshot.
        {
            let mut last_names = self.last_names.lock().unwrap_or_else(|e| e.into_inner());
            let channels = inputs
                .iter()
                .map(|&n| ChannelId::Input(n))
                .chain(auxes_of_interest.iter().map(|&n| ChannelId::Aux(n)));
            for channel in channels {
                let addr = ParameterAddress {
                    channel,
                    parameter: ParameterPath::Name,
                };
                let Some(ParameterValue::String(name)) = state.get(&addr) else {
                    continue;
                };
                if last_names.get(&addr.channel) != Some(name) {
                    last_names.insert(addr.channel.clone(), name.clone());
                    self.publish(MonitorStateEvent::NameState {
                        channel: addr.channel,
                        name: name.clone(),
                    });
                }
            }
        }

        // Poll aux fader/mute for permitted auxes
        for &aux in &auxes_of_interest {
            let fader_val = state.get(&ParameterAddress {
                channel: ChannelId::Aux(aux),
                parameter: ParameterPath::Fader,
            });
            let mute_val = state.get(&ParameterAddress {
                channel: ChannelId::Aux(aux),
                parameter: ParameterPath::Mute,
            });

            let fader = fader_val.and_then(|v| v.as_float()).unwrap_or(FADER_INF_DB);
            let mute = mute_val.and_then(|v| v.as_bool()).unwrap_or(false);

            let new_aux_state = (fader, mute);
            if let Some(old) = last_aux_state.get(&aux) {
                if (old.0 - new_aux_state.0).abs() < 0.001 && old.1 == new_aux_state.1 {
                    continue;
                }
            }

            // Per-parameter 20Hz rate limit
            if let Some(last_push) = last_aux_push_times.get(&aux) {
                if now.duration_since(*last_push) < min_interval {
                    deferred = true;
                    continue;
                }
            }

            last_aux_state.insert(aux, new_aux_state);
            last_aux_push_times.insert(aux, now);

            self.publish(MonitorStateEvent::AuxState { aux, fader, mute });
        }

        // Record this generation as seen only once nothing is held back, so a
        // deferred change goes out on a later poll even if the desk is quiet
        // by then. It used to be recorded up front, and the last value of a
        // fast move could wait for the 10 s heartbeat snapshot (audit A5).
        if !deferred {
            *last_generation = current_gen;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::ConsoleConfig;
    use crate::model::monitor::{ClientEndpoint, MonitorClient};
    use crate::osc::encode;
    use std::net::SocketAddr;
    use std::time::Instant;

    /// Create a test engine with a dummy sender that will fail to send
    /// (we don't have a real console, but we can test the logic).
    fn make_test_engine() -> MonitorEngine {
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        // Create a sender that points to localhost — sends will fail but that's fine for tests
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sender = rt.block_on(async {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let console_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
            OscSender::new(std::sync::Arc::new(socket), console_addr)
        });
        let (events, _events_rx) = broadcast::channel(16);
        MonitorEngine::new(state, sender, events)
    }

    fn make_manager_with_clients() -> MonitorManager {
        let mut mgr = MonitorManager::new();

        let mut drummer = MonitorClient::new("Drummer".into(), vec![1, 2], vec![]);
        drummer.endpoint = Some(ClientEndpoint::Udp("192.168.1.100:9000".parse().unwrap()));
        drummer.note_phone("192.168.1.100:9000".parse().unwrap());
        drummer.last_seen = Some(Instant::now());
        mgr.add_client(drummer);

        let keys = MonitorClient::new("Keys".into(), vec![3], vec![1, 2, 3]);
        mgr.add_client(keys);

        mgr
    }

    #[test]
    fn permission_denied_for_unpermitted_aux() {
        let mgr = make_manager_with_clients();
        // Keys has aux 3 only — aux 1 should be denied
        let keys = mgr.find_by_name("Keys").unwrap();
        assert!(!keys.is_permitted(1, 1));
    }

    #[test]
    fn permission_allowed_for_permitted() {
        let mgr = make_manager_with_clients();
        let drummer = mgr.find_by_name("Drummer").unwrap();
        // Drummer has aux 1,2 and all inputs
        assert!(drummer.is_permitted(5, 1));
        assert!(drummer.is_permitted(30, 2));
    }

    #[test]
    fn unknown_client_not_found() {
        let mgr = make_manager_with_clients();
        assert!(mgr.find_by_name("Unknown").is_none());
    }

    #[test]
    fn send_param_to_address_mapping() {
        // Verify our parameter path construction
        let addr = ParameterAddress {
            channel: ChannelId::Input(5),
            parameter: ParameterPath::SendLevel(2),
        };
        let value = ParameterValue::Float(-10.0);
        let encoded = encode::encode_parameter(&addr, &value);
        assert!(encoded.is_some());
        let (path, _) = encoded.unwrap();
        assert!(path.contains("send"));
    }

    #[test]
    fn echo_skips_source_and_disconnected() {
        let mgr = make_manager_with_clients();
        // Only Drummer is connected (Keys is not)
        // Echo from Drummer should not target Drummer or disconnected Keys
        let connected: Vec<_> = mgr
            .clients
            .values()
            .filter(|c| {
                c.is_connected()
                    && !c.name.eq_ignore_ascii_case("Drummer")
                    && c.permitted_auxes.contains(&1)
            })
            .collect();
        assert!(connected.is_empty());
    }

    /// Consume and discard every datagram queued on `sock` (used to flush the
    /// connect-time state snapshot before asserting on later traffic).
    async fn drain(sock: &tokio::net::UdpSocket) {
        let mut buf = [0u8; 4096];
        while tokio::time::timeout(
            std::time::Duration::from_millis(150),
            sock.recv_from(&mut buf),
        )
        .await
        .is_ok()
        {}
    }

    /// Receive one OSC message's address path, or `None` if nothing arrives in
    /// 200 ms (reliable on loopback as a "nothing was sent" check).
    async fn recv_path(sock: &tokio::net::UdpSocket) -> Option<String> {
        let mut buf = [0u8; 4096];
        match tokio::time::timeout(
            std::time::Duration::from_millis(200),
            sock.recv_from(&mut buf),
        )
        .await
        {
            Ok(Ok((n, _))) => match rosc::decoder::decode_udp(&buf[..n]) {
                Ok((_, rosc::OscPacket::Message(m))) => Some(m.addr),
                _ => None,
            },
            _ => None,
        }
    }

    /// End-to-end coexistence gate (no web server): two native clients sharing
    /// aux 1. A move on client A forwards to the console and echoes to client B
    /// but not back to A — the pre-bridge behaviour, now via the broadcast +
    /// UDP fan-out.
    #[tokio::test]
    async fn end_to_end_command_forwards_and_echoes_to_peer_not_source() {
        use crate::console::monitor_event::{MonitorStateEvent, run_udp_fanout};
        use crate::osc::monitor_server::MonitorServer;
        use std::time::Duration;
        use tokio::net::UdpSocket;

        // A real "console" socket so the GP-OSC forward succeeds — the echo
        // only fires when the forward succeeds.
        let console_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let console_addr = console_sock.local_addr().unwrap();
        let local_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let console_sender = OscSender::new(local_sock, console_addr);

        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events_tx, _) = broadcast::channel::<MonitorStateEvent>(256);
        let engine = MonitorEngine::new(state, console_sender, events_tx.clone());

        // Two native clients; both permit aux 1, all inputs.
        let client_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = client_a.local_addr().unwrap();
        let addr_b = client_b.local_addr().unwrap();

        let manager = Arc::new(RwLock::new(MonitorManager::new()));
        {
            let mut mgr = manager.write().await;
            mgr.add_client(MonitorClient::new("A".into(), vec![1], vec![]));
            mgr.add_client(MonitorClient::new("B".into(), vec![1], vec![]));
        }

        let (monitor_sender, _rx) = MonitorServer::start("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        tokio::spawn(run_udp_fanout(
            events_tx.subscribe(),
            monitor_sender,
            manager.clone(),
        ));

        // Both clients connect (sets endpoint + triggers a full-state snapshot).
        {
            let mut mgr = manager.write().await;
            engine
                .handle_command(
                    MonitorCommand::Connect {
                        client_name: "A".into(),
                        endpoint: ClientEndpoint::Udp(addr_a),
                    },
                    &mut mgr,
                )
                .await;
            engine
                .handle_command(
                    MonitorCommand::Connect {
                        client_name: "B".into(),
                        endpoint: ClientEndpoint::Udp(addr_b),
                    },
                    &mut mgr,
                )
                .await;
        }

        // The snapshot reaches A, then flush both clients' snapshot bursts.
        let mut buf = [0u8; 4096];
        assert!(
            tokio::time::timeout(Duration::from_millis(300), client_a.recv_from(&mut buf))
                .await
                .is_ok(),
            "A should receive a state snapshot on connect"
        );
        drain(&client_a).await;
        drain(&client_b).await;

        // A moves a send on aux 1.
        {
            let mut mgr = manager.write().await;
            engine
                .handle_command(
                    MonitorCommand::SetSendLevel {
                        client_name: "A".into(),
                        input_ch: 5,
                        aux_ch: 1,
                        value: -6.0,
                        endpoint: ClientEndpoint::Udp(addr_a),
                    },
                    &mut mgr,
                )
                .await;
        }

        // Console received the forwarded change.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), console_sock.recv_from(&mut buf))
                .await
                .is_ok(),
            "console should receive the forwarded send change"
        );

        // B received the echo; A (the source) did not.
        let b_path = recv_path(&client_b)
            .await
            .expect("B should receive the echo");
        assert_eq!(b_path, "/monitor/state/send/5/1/level");
        assert!(
            recv_path(&client_a).await.is_none(),
            "source A must not receive its own echo"
        );
    }

    /// NaN or ±inf from a monitor client is refused before the optimistic
    /// mirror write (audit H3). A finite value still goes through, so the
    /// test can't pass by rejecting everything.
    #[tokio::test]
    async fn non_finite_monitor_values_never_reach_the_mirror() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, _rx) = broadcast::channel(16);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("A".into(), vec![1], vec![]));
        let endpoint = ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap());

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for cmd in [
                MonitorCommand::SetSendLevel {
                    client_name: "A".into(),
                    input_ch: 5,
                    aux_ch: 1,
                    value: bad,
                    endpoint,
                },
                MonitorCommand::SetSendPan {
                    client_name: "A".into(),
                    input_ch: 5,
                    aux_ch: 1,
                    value: bad,
                    endpoint,
                },
                MonitorCommand::SetAuxFader {
                    client_name: "A".into(),
                    aux_ch: 1,
                    value: bad,
                    endpoint,
                },
            ] {
                engine.handle_command(cmd, &mut mgr).await;
            }
        }
        assert_eq!(state.read().await.parameter_count(), 0);

        engine
            .handle_command(
                MonitorCommand::SetSendLevel {
                    client_name: "A".into(),
                    input_ch: 5,
                    aux_ch: 1,
                    value: -6.0,
                    endpoint,
                },
                &mut mgr,
            )
            .await;
        assert_eq!(state.read().await.parameter_count(), 1);
    }

    /// A phone and a web page on one profile: each gets the state it asks for,
    /// and a move on one is news to the other. Without its state, the page
    /// shows every send off, and drags start from there.
    #[tokio::test]
    async fn a_phone_and_a_page_on_one_profile_are_told_apart() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, mut rx) = broadcast::channel(16);
        let engine = MonitorEngine::new(state, sender, events);
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("A".into(), vec![1], vec![5]));
        let phone = ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap());
        let page = ClientEndpoint::Ws(1);

        for (cmd, to) in [
            (
                MonitorCommand::Connect {
                    client_name: "A".into(),
                    endpoint: phone,
                },
                phone,
            ),
            (
                MonitorCommand::RequestState {
                    client_name: "A".into(),
                    endpoint: page,
                },
                page,
            ),
        ] {
            engine.handle_command(cmd, &mut mgr).await;
            match rx.try_recv() {
                Ok(MonitorStateEvent::ClientState { endpoint, .. }) => assert_eq!(endpoint, to),
                other => panic!("{other:?}"),
            }
        }
        for from in [page, phone] {
            let cmd = MonitorCommand::SetSendLevel {
                client_name: "A".into(),
                input_ch: 5,
                aux_ch: 1,
                value: -6.0,
                endpoint: from,
            };
            engine.handle_command(cmd, &mut mgr).await;
            match rx.try_recv() {
                Ok(MonitorStateEvent::SendEcho { source, .. }) => assert_eq!(source, from),
                other => panic!("{other:?}"),
            }
        }
    }

    /// Audit M15: a send or aux the desk doesn't have is refused before it
    /// reaches the mirror, even for a profile that may see every input.
    #[tokio::test]
    async fn channels_the_desk_lacks_are_refused() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        // The default desk: 48 inputs, 8 auxes.
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, _rx) = broadcast::channel(16);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("A".into(), vec![1, 12], vec![]));
        let endpoint = ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap());
        let level = |input_ch, aux_ch| MonitorCommand::SetSendLevel {
            client_name: "A".into(),
            input_ch,
            aux_ch,
            value: -6.0,
            endpoint,
        };

        for cmd in [
            level(78, 1), // past the inputs, into GP bus space
            level(49, 1), // past this desk's 48 inputs
            level(5, 12), // permitted, but the desk has 8 auxes
            MonitorCommand::SetAuxFader {
                client_name: "A".into(),
                aux_ch: 12,
                value: -6.0,
                endpoint,
            },
        ] {
            engine.handle_command(cmd, &mut mgr).await;
        }
        assert_eq!(state.read().await.parameter_count(), 0);

        engine.handle_command(level(48, 1), &mut mgr).await;
        assert_eq!(state.read().await.parameter_count(), 1);
    }

    /// Audit A7. A connect naming no profile gets an answer, so the phone
    /// can say "name not recognised" instead of "Connecting…" forever.
    #[tokio::test]
    async fn an_unknown_name_is_told_so() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, mut rx) = broadcast::channel(16);
        let engine = MonitorEngine::new(state, sender, events);
        let mut mgr = MonitorManager::new();
        mgr.add_client(MonitorClient::new("Drummer".into(), vec![1], vec![]));
        let endpoint = ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap());

        engine
            .handle_command(
                MonitorCommand::Connect {
                    client_name: "Drumer".into(),
                    endpoint,
                },
                &mut mgr,
            )
            .await;

        match rx.try_recv() {
            Ok(MonitorStateEvent::UnknownClient { endpoint: to, name }) => {
                assert_eq!(to, endpoint);
                assert_eq!(name, "Drumer");
            }
            other => panic!("expected UnknownClient, got {other:?}"),
        }
    }

    /// Audit A5. A change the 20 Hz rate limit holds back is pushed on a
    /// later poll even when nothing else changes. It used to wait for the
    /// next unrelated state change or the 10 s snapshot, so a phone could
    /// sit on a level from the middle of a fast move.
    #[tokio::test]
    async fn a_rate_limited_change_is_pushed_without_further_changes() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, mut rx) = broadcast::channel(64);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut mgr = MonitorManager::new();
        let mut client = MonitorClient::new("A".into(), vec![1], vec![5]);
        client.endpoint = Some(ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap()));
        client.note_phone("127.0.0.1:9".parse().unwrap());
        client.last_seen = Some(Instant::now());
        mgr.add_client(client);

        let mut sends = HashMap::new();
        let mut auxes = HashMap::new();
        let mut generation = 0;
        let mut send_times = HashMap::new();
        let mut aux_times = HashMap::new();
        let level = ParameterAddress {
            channel: ChannelId::Input(5),
            parameter: ParameterPath::SendLevel(1),
        };
        // Polls once and returns the levels pushed for input 5 → aux 1.
        macro_rules! poll {
            () => {{
                engine
                    .poll_and_push_state_changes(
                        &mut sends,
                        &mut auxes,
                        &mut generation,
                        &mut send_times,
                        &mut aux_times,
                        &mgr,
                    )
                    .await;
                let mut pushed = Vec::new();
                while let Ok(event) = rx.try_recv() {
                    if let MonitorStateEvent::SendState {
                        input: 5,
                        aux: 1,
                        level,
                        ..
                    } = event
                    {
                        pushed.push(level);
                    }
                }
                pushed
            }};
        }

        state
            .write()
            .await
            .update(level.clone(), ParameterValue::Float(-60.0));
        assert_eq!(poll!(), vec![-60.0]);

        // The move's last value lands inside the 50 ms window: held back.
        state
            .write()
            .await
            .update(level.clone(), ParameterValue::Float(-70.0));
        assert!(poll!().is_empty());

        // Nothing else changes, yet it still goes out once the window ends.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(poll!(), vec![-70.0]);
        assert!(poll!().is_empty());
    }

    /// A value that changed while its client was away and changes back once it
    /// has returned is pushed, though the last push had the same value. The
    /// other client, on another aux, stays connected throughout.
    #[tokio::test]
    async fn a_change_back_after_a_reconnect_is_pushed() {
        let (engine, state, mut rx, mut mgr, _console) = engine_with_two_clients().await;
        let b = mgr.find_by_name_mut("B").unwrap();
        b.permitted_auxes = vec![2];
        let level = ParameterAddress {
            channel: ChannelId::Input(5),
            parameter: ParameterPath::SendLevel(2),
        };
        let fader = ParameterAddress {
            channel: ChannelId::Aux(2),
            parameter: ParameterPath::Fader,
        };
        let name = ParameterAddress {
            channel: ChannelId::Aux(2),
            parameter: ParameterPath::Name,
        };
        let (mut sends, mut auxes, mut generation, mut send_times, mut aux_times) = (
            HashMap::new(),
            HashMap::new(),
            0,
            HashMap::new(),
            HashMap::new(),
        );
        // Sets all three, polls, and returns how many of them were pushed.
        macro_rules! set_and_poll {
            ($db:expr, $name:expr) => {{
                {
                    let mut st = state.write().await;
                    st.update(level.clone(), ParameterValue::Float($db));
                    st.update(fader.clone(), ParameterValue::Float($db));
                    st.update(name.clone(), ParameterValue::String($name.into()));
                }
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                engine
                    .poll_and_push_state_changes(
                        &mut sends,
                        &mut auxes,
                        &mut generation,
                        &mut send_times,
                        &mut aux_times,
                        &mgr,
                    )
                    .await;
                let mut pushed = 0;
                while let Ok(event) = rx.try_recv() {
                    pushed += match event {
                        MonitorStateEvent::SendState {
                            input: 5, aux: 2, ..
                        }
                        | MonitorStateEvent::AuxState { aux: 2, .. }
                        | MonitorStateEvent::NameState {
                            channel: ChannelId::Aux(2),
                            ..
                        } => 1,
                        _ => 0,
                    };
                }
                pushed
            }};
        }

        assert_eq!(set_and_poll!(-20.0, "Keys"), 3);
        mgr.find_by_name_mut("B").unwrap().last_seen = None;
        assert_eq!(set_and_poll!(-6.0, "Piano"), 0);
        mgr.find_by_name_mut("B").unwrap().last_seen = Some(Instant::now());
        assert_eq!(set_and_poll!(-20.0, "Keys"), 3);
    }

    /// Polls `engine` once with fresh bookkeeping and returns the desk-link
    /// and name events.
    async fn poll_link_and_names(
        engine: &MonitorEngine,
        rx: &mut broadcast::Receiver<MonitorStateEvent>,
        generation: &mut u64,
        mgr: &MonitorManager,
    ) -> (Vec<bool>, Vec<(ChannelId, String)>) {
        engine
            .poll_and_push_state_changes(
                &mut HashMap::new(),
                &mut HashMap::new(),
                generation,
                &mut HashMap::new(),
                &mut HashMap::new(),
                mgr,
            )
            .await;
        let (mut links, mut names) = (Vec::new(), Vec::new());
        while let Ok(event) = rx.try_recv() {
            match event {
                MonitorStateEvent::ConsoleLink { connected } => links.push(connected),
                MonitorStateEvent::NameState { channel, name } => names.push((channel, name)),
                _ => {}
            }
        }
        (links, names)
    }

    /// Losing the desk and entering offline mode are published once each,
    /// although neither changes a parameter; a status query says the same.
    #[tokio::test]
    async fn losing_the_desk_or_going_offline_is_published() {
        use crate::model::state::ConnectionHealth;
        use std::sync::atomic::{AtomicBool, Ordering};

        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut sender = OscSender::new(socket, "127.0.0.1:1".parse().unwrap());
        let offline = Arc::new(AtomicBool::new(false));
        sender.set_offline_flag(offline.clone());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, mut rx) = broadcast::channel(64);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut mgr = MonitorManager::new();
        let mut generation = 0;
        macro_rules! links {
            () => {
                poll_link_and_names(&engine, &mut rx, &mut generation, &mgr)
                    .await
                    .0
            };
        }

        assert_eq!(links!(), vec![false], "no desk yet");
        state.write().await.health = ConnectionHealth::Connected;
        assert_eq!(links!(), vec![true]);
        state.write().await.health = ConnectionHealth::Idle;
        assert!(links!().is_empty(), "a quiet desk is still there");
        state.write().await.health = ConnectionHealth::Lost;
        assert_eq!(links!(), vec![false]);
        state.write().await.health = ConnectionHealth::Connected;
        assert_eq!(links!(), vec![true]);
        offline.store(true, Ordering::Relaxed);
        assert_eq!(links!(), vec![false]);

        let endpoint = ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap());
        engine
            .handle_command(MonitorCommand::QueryConsoleStatus { endpoint }, &mut mgr)
            .await;
        assert!(matches!(
            rx.try_recv(),
            Ok(MonitorStateEvent::ConsoleStatus {
                connected: false,
                ..
            })
        ));
    }

    /// A name received or changed after the client's snapshot is pushed, once.
    #[tokio::test]
    async fn name_changes_are_pushed() {
        let (engine, state, mut rx, mut mgr, _console) = engine_with_two_clients().await;
        // Both clients see inputs 5 and 6 only.
        for client in mgr.clients.values_mut() {
            client.visible_inputs = vec![5, 6];
        }
        let mut generation = 0;
        macro_rules! names {
            () => {
                poll_link_and_names(&engine, &mut rx, &mut generation, &mgr)
                    .await
                    .1
            };
        }
        let rename = async |channel: ChannelId, name: &str| {
            state.write().await.update(
                ParameterAddress {
                    channel,
                    parameter: ParameterPath::Name,
                },
                ParameterValue::String(name.into()),
            );
        };

        rename(ChannelId::Input(5), "Kick").await;
        rename(ChannelId::Input(9), "Not theirs").await;
        assert_eq!(names!(), vec![(ChannelId::Input(5), "Kick".to_string())]);
        rename(ChannelId::Aux(1), "Drums").await;
        assert_eq!(names!(), vec![(ChannelId::Aux(1), "Drums".to_string())]);
        rename(ChannelId::Input(5), "Snare").await;
        assert_eq!(names!(), vec![(ChannelId::Input(5), "Snare".to_string())]);
        assert!(names!().is_empty());
    }

    /// An engine whose console link reaches a real socket (so forwards
    /// succeed), with clients A and B connected on aux 1.
    async fn engine_with_two_clients() -> (
        MonitorEngine,
        Arc<RwLock<ConsoleState>>,
        broadcast::Receiver<MonitorStateEvent>,
        MonitorManager,
        tokio::net::UdpSocket,
    ) {
        let console = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local, console.local_addr().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, rx) = broadcast::channel(256);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut mgr = MonitorManager::new();
        for (name, port) in [("A", 9001), ("B", 9002)] {
            let mut c = MonitorClient::new(name.into(), vec![1], vec![]);
            c.endpoint = Some(ClientEndpoint::Udp(
                format!("127.0.0.1:{port}").parse().unwrap(),
            ));
            c.note_phone(format!("127.0.0.1:{port}").parse().unwrap());
            c.last_seen = Some(Instant::now());
            mgr.add_client(c);
        }
        (engine, state, rx, mgr, console)
    }

    /// Audit A5: the poll doesn't push a client's own change back to it, and
    /// anything else still reaches everyone.
    #[tokio::test]
    async fn a_clients_own_change_is_not_pushed_back_to_it() {
        let (engine, state, mut rx, mut mgr, _console) = engine_with_two_clients().await;
        let a = ClientEndpoint::Udp("127.0.0.1:9001".parse().unwrap());
        let send = |p: ParameterPath| ParameterAddress {
            channel: ChannelId::Input(5),
            parameter: p,
        };
        {
            let mut st = state.write().await;
            st.update(
                send(ParameterPath::SendLevel(1)),
                ParameterValue::Float(-20.0),
            );
            st.update(send(ParameterPath::SendPan(1)), ParameterValue::Float(0.0));
            st.update(
                send(ParameterPath::SendEnabled(1)),
                ParameterValue::Bool(true),
            );
        }
        let (mut sends, mut auxes, mut generation, mut send_times, mut aux_times) = (
            HashMap::new(),
            HashMap::new(),
            0,
            HashMap::new(),
            HashMap::new(),
        );
        macro_rules! poll {
            () => {{
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                engine
                    .poll_and_push_state_changes(
                        &mut sends,
                        &mut auxes,
                        &mut generation,
                        &mut send_times,
                        &mut aux_times,
                        &mgr,
                    )
                    .await;
                let mut pushed = Vec::new();
                while let Ok(event) = rx.try_recv() {
                    if let MonitorStateEvent::SendState {
                        input: 5,
                        aux: 1,
                        level,
                        pan,
                        skip,
                        ..
                    } = event
                    {
                        pushed.push((level, pan, skip));
                    }
                }
                pushed
            }};
        }
        assert_eq!(poll!(), vec![(-20.0, 0.0, None)]);

        // A moves the level: pushed to everyone but A.
        engine
            .handle_command(
                MonitorCommand::SetSendLevel {
                    client_name: "A".into(),
                    input_ch: 5,
                    aux_ch: 1,
                    value: -6.0,
                    endpoint: a,
                },
                &mut mgr,
            )
            .await;
        assert_eq!(poll!(), vec![(-6.0, 0.0, Some(a))]);

        // The desk moves the pan: everyone, A included.
        state
            .write()
            .await
            .update(send(ParameterPath::SendPan(1)), ParameterValue::Float(0.5));
        assert_eq!(poll!(), vec![(-6.0, 0.5, None)]);
    }

    /// Audit A5: a heartbeat (a repeated Connect) doesn't bring a full
    /// snapshot each time; a new connection and an explicit request do.
    #[tokio::test]
    async fn heartbeats_do_not_resend_the_whole_state() {
        let (engine, _state, mut rx, mut mgr, _console) = engine_with_two_clients().await;
        let a = ClientEndpoint::Udp("127.0.0.1:9001".parse().unwrap());
        let connect = || MonitorCommand::Connect {
            client_name: "A".into(),
            endpoint: a,
        };
        let mut snapshots = || {
            let mut n = 0;
            while let Ok(event) = rx.try_recv() {
                if matches!(event, MonitorStateEvent::ClientState { .. }) {
                    n += 1;
                }
            }
            n
        };

        engine.handle_command(connect(), &mut mgr).await;
        assert_eq!(snapshots(), 1, "the first connect");
        engine.handle_command(connect(), &mut mgr).await;
        engine.handle_command(connect(), &mut mgr).await;
        assert_eq!(snapshots(), 0, "heartbeats");
        engine
            .handle_command(
                MonitorCommand::RequestState {
                    client_name: "A".into(),
                    endpoint: a,
                },
                &mut mgr,
            )
            .await;
        assert_eq!(snapshots(), 1, "an explicit request");

        // A profile the operator changed or reordered comes with the next
        // heartbeat, once.
        for auxes in [vec![1, 2], vec![2, 1]] {
            mgr.find_by_name_mut("A").unwrap().permitted_auxes = auxes;
            engine.handle_command(connect(), &mut mgr).await;
            assert_eq!(snapshots(), 1, "a changed profile");
            engine.handle_command(connect(), &mut mgr).await;
            assert_eq!(snapshots(), 0, "and then heartbeats again");
        }
    }

    /// A send the desk hasn't reported yet reads as off, never 0 dB: clients
    /// drag relative to the value shown, so a false unity would turn a nudge
    /// on a muted send into about −3 dB in someone's ears (audit R0).
    /// A move made in Offline mode goes nowhere. The client is told so once it
    /// has let go, although nothing else has changed.
    #[tokio::test]
    async fn a_move_refused_offline_is_put_right_at_the_client() {
        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut sender = OscSender::new(socket, "127.0.0.1:1".parse().unwrap());
        sender.set_offline_flag(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let addr = ParameterAddress {
            channel: ChannelId::Input(5),
            parameter: ParameterPath::SendLevel(1),
        };
        state
            .write()
            .await
            .update(addr, ParameterValue::Float(-10.0));
        let (events, mut rx) = broadcast::channel(64);
        let engine = MonitorEngine::new(state, sender, events);
        let mut client = MonitorClient::new("A".into(), vec![1], vec![5]);
        client.endpoint = Some(ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap()));
        client.note_phone("127.0.0.1:9".parse().unwrap());
        client.last_seen = Some(Instant::now());
        let mut mgr = MonitorManager::new();
        mgr.add_client(client);

        let (mut sends, mut auxes) = (HashMap::new(), HashMap::new());
        let (mut send_times, mut aux_times) = (HashMap::new(), HashMap::new());
        let mut generation = 0;
        let mut pushed = Vec::new();
        for ms in (0..700).step_by(10) {
            // A drag of 100 ms, once the first state is out.
            if (100..200).contains(&ms) {
                let value = ParameterValue::Float(-40.0);
                assert!(
                    !engine
                        .forward_send_change(5, 1, SendParam::Level, &value)
                        .await
                );
            }
            engine
                .poll_and_push_state_changes(
                    &mut sends,
                    &mut auxes,
                    &mut generation,
                    &mut send_times,
                    &mut aux_times,
                    &mgr,
                )
                .await;
            while let Ok(event) = rx.try_recv() {
                if let MonitorStateEvent::SendState { level, .. } = event {
                    pushed.push((ms, level));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(pushed.len(), 2, "{pushed:?}");
        assert!(pushed[1].0 > 400 && pushed[1].1 == -10.0, "{pushed:?}");
    }

    #[tokio::test]
    async fn unmirrored_sends_read_as_off() {
        let local_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sender = OscSender::new(local_sock, "127.0.0.1:1".parse().unwrap());
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let (events, mut rx) = broadcast::channel(64);
        let engine = MonitorEngine::new(state.clone(), sender, events);
        let mut client = MonitorClient::new("A".into(), vec![1], vec![5]);
        client.endpoint = Some(ClientEndpoint::Udp("127.0.0.1:9".parse().unwrap()));
        client.note_phone("127.0.0.1:9".parse().unwrap());
        client.last_seen = Some(Instant::now());

        // Snapshot: nothing mirrored at all.
        let endpoint = client.endpoint.unwrap();
        engine.publish_client_state(&client, endpoint).await;
        let mut snapshot = None;
        while let Ok(event) = rx.try_recv() {
            if let MonitorStateEvent::ClientState { snapshot: s, .. } = event {
                snapshot = Some(s);
            }
        }
        let snapshot = snapshot.expect("a snapshot is published");
        assert_eq!(snapshot.sends, vec![(5, 1, FADER_INF_DB, 0.0, false)]);

        // Poll: only the send's on-switch has been mirrored, not its level.
        let mut mgr = MonitorManager::new();
        mgr.add_client(client);
        state.write().await.update(
            ParameterAddress {
                channel: ChannelId::Input(5),
                parameter: ParameterPath::SendEnabled(1),
            },
            ParameterValue::Bool(true),
        );
        engine
            .poll_and_push_state_changes(
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut 0,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mgr,
            )
            .await;
        let mut pushed = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let MonitorStateEvent::SendState {
                input: 5,
                aux: 1,
                level,
                on,
                ..
            } = event
            {
                pushed.push((level, on));
            }
        }
        assert_eq!(pushed, vec![(FADER_INF_DB, true)]);
    }
}
