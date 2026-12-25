use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::console::console_tx::SentLog;
use crate::console::discovery::apply_channel_counts;
use crate::console::gang_engine::GangEngine;
use crate::console::gang_manager::GangManager;
use crate::console::inbound::{self, InboundSource};
use crate::console::macro_manager::MacroManager;
use crate::console::mirror_sync::{DumpPhase, DumpProgress, MirrorSync, OfflineWatch};
use crate::console::pan_link_engine::PanLinkEngine;
use crate::model::dirty_tracker::DirtyTracker;
use crate::model::recall_progress::{RecallKind, RecallProgress};
use crate::model::state::{ConnectionHealth, ConsoleState};
use crate::osc::client::{OscSender, ReceivedOscMessage};
use crate::osc::encode::SystemCommand;
use crate::osc::parse::{self, ParsedOscMessage};

// ── Connection-health tunables ─────────────────────────────────────────
// Tweak these once we test against the real S21+ — `/console/resend` is known
// to be slow on first reply, so don't make IDLE_THRESHOLD too aggressive.

/// No inbound traffic for this long → start sending pings.
const IDLE_THRESHOLD: Duration = Duration::from_secs(5);
/// While idle, send a ping this often.
const PING_INTERVAL: Duration = Duration::from_secs(2);
/// After this many unanswered pings, force a `/console/resend` to refresh.
const MAX_UNANSWERED_PINGS: u8 = 3;
/// Loop tick rate for the idle/ping check.
const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// How long to wait for the channel counts before asking for the dump anyway.
const COUNTS_TIMEOUT: Duration = Duration::from_secs(3);
/// While the desk answers but has not given its counts, ask again this often.
const COUNTS_RETRY: Duration = Duration::from_secs(5);
/// How often in a row a dump is asked for again from a desk that answers but
/// sends no values, which may still be starting up.
const EMPTY_DUMP_RETRIES: u8 = 3;

/// Bundle of daemon-wide handles that travel together through the connection
/// pipeline (audit M10). Cheap to clone — every field is `Arc<…>`. Replaces
/// the 9-argument cluster that `connect_from_parts` / `run_loop` /
/// `process_message` used to take. iPad-protocol setup functions in
/// [`crate::console::ipad_connection`] only need a 3-field subset (state /
/// dirty_tracker / offline_mode) and continue to take those individually
/// rather than carry dead fields.
#[derive(Clone)]
pub struct DaemonState {
    pub state: Arc<RwLock<ConsoleState>>,
    pub macro_manager: Arc<RwLock<MacroManager>>,
    pub gang_engine: Arc<RwLock<GangEngine>>,
    pub gang_manager: Arc<RwLock<GangManager>>,
    pub pan_link_engine: Arc<RwLock<PanLinkEngine>>,
    pub dirty_tracker: Arc<RwLock<DirtyTracker>>,
    pub offline_mode: Arc<AtomicBool>,
    /// Shared progress handle for long parameter transfers. The dump loop here
    /// drives it on connect / recovery resend; the recall engines drive it for
    /// snapshot/cue/macro recalls; the UI polls it to render the progress line.
    pub recall_progress: Arc<RecallProgress>,
    /// Address of the most recently dispatched parameter from the
    /// console. Used by the Macros tab "track latest OSC" affordance to
    /// mirror the operator's currently-touched parameter into the Add
    /// Step form. Updated unconditionally on every inbound parameter
    /// (one address clone per message — negligible).
    pub last_received: Arc<RwLock<Option<crate::model::parameter::ParameterAddress>>>,
    /// Forwards the desk's current snapshot row (from inbound GP OSC) to the
    /// follow-mode dispatcher so Console→App follow works in every mode.
    /// `None` when there is no dispatcher to feed (e.g. headless).
    pub console_snapshot_tx: Option<tokio::sync::mpsc::Sender<i32>>,
    /// Lock-free console-load suppression window. While active (just after a
    /// memory fire or a desk-reported load), `process_message` skips gang/pan
    /// propagation so the app doesn't re-propagate the desk's coherent
    /// snapshot-load flood back at the console.
    pub console_load_suppression: crate::console::snapshot_engine::ConsoleLoadSuppression,
    /// Shared live-override registry for timed cue recalls. The inbound path
    /// consults it so that an operator move (hands on the console) during a
    /// pre-wait or fade cancels the automation for exactly that
    /// `(channel, parameter)`. `None` when no recall engine is attached.
    pub automation_override: Option<crate::console::automation_registry::AutomationOverride>,
    /// Shared recently-sent log: every engine `ConsoleTx` records successful
    /// writes here, and the inbound chain consults it so the iPad/Pad link's
    /// echo of our own write isn't mistaken for an operator move (GP OSC
    /// doesn't echo, so it's inert for GP-only sessions).
    pub sent_log: SentLog,
}

impl DaemonState {
    /// Which mirrored values the desk is still being asked for, so the answers
    /// aren't taken for operator moves. Fresh for each connection, like the
    /// sent-value log that carries it.
    pub fn mirror_sync(&self) -> &MirrorSync {
        self.sent_log.mirror_sync()
    }
}

/// Connection manager handles the lifecycle of the console connection.
pub struct ConnectionManager {
    sender: OscSender,
    daemon: DaemonState,
}

impl ConnectionManager {
    /// Get a reference to the shared console state.
    pub fn state(&self) -> Arc<RwLock<ConsoleState>> {
        self.daemon.state.clone()
    }

    /// Get a clone of the sender for sending commands.
    pub fn sender(&self) -> OscSender {
        self.sender.clone()
    }

    /// Get a reference to the macro manager.
    pub fn macro_manager(&self) -> Arc<RwLock<MacroManager>> {
        self.daemon.macro_manager.clone()
    }

    /// Build a ConnectionManager from pre-created parts (when OscClient was created externally).
    /// Spawns the state mirror loop with cancellation support.
    ///
    /// On connect, the loop sends `/console/resend` and `/console/channel/counts` to
    /// populate the parameter database and discover the bus layout. While running, an
    /// idle-triggered ping/pong heartbeat watches link health; if pings go unanswered
    /// for long enough, a recovery `/console/resend` is issued.
    pub fn connect_from_parts(
        sender: OscSender,
        rx: tokio::sync::mpsc::Receiver<ReceivedOscMessage>,
        daemon: DaemonState,
        cancel: CancellationToken,
    ) -> Self {
        info!("ConnectionManager created from parts");

        tokio::spawn(run_loop(sender.clone(), rx, daemon.clone(), cancel.clone()));

        Self { sender, daemon }
    }

    /// Get a reference to the dirty tracker.
    pub fn dirty_tracker(&self) -> Arc<RwLock<DirtyTracker>> {
        self.daemon.dirty_tracker.clone()
    }

    /// Get a reference to the gang engine.
    pub fn gang_engine(&self) -> Arc<RwLock<GangEngine>> {
        self.daemon.gang_engine.clone()
    }

    /// Get a reference to the gang manager.
    pub fn gang_manager(&self) -> Arc<RwLock<GangManager>> {
        self.daemon.gang_manager.clone()
    }

    /// Get a reference to the pan link engine.
    pub fn pan_link_engine(&self) -> Arc<RwLock<PanLinkEngine>> {
        self.daemon.pan_link_engine.clone()
    }
}

/// Fills the mirror from the desk, and does it again whenever the mirror may
/// have fallen behind: after a silence, and at the end of Offline mode.
///
/// Counts first, so the bus messages of the dump are read with the right
/// aux/group split, then `/console/resend`, then the values the dump left
/// out. Until all that has landed, [`MirrorSync`] tells the inbound chain that
/// these values are not operator moves.
struct Resync {
    phase: SyncPhase,
    /// Values the last dump left out and the desk has been asked for.
    gap_check: Option<GapCheck>,
    /// The desk has given its channel counts since the last `start`.
    counts_known: bool,
    counts_asked: Instant,
    /// The desk went silent before the mirror was filled or while it was in
    /// use. The first sign of life starts over.
    behind: bool,
    empty_dumps: u8,
}

enum SyncPhase {
    Idle,
    /// Waiting for the channel counts.
    Counts,
    Dump(DumpProgress),
}

impl Resync {
    fn new() -> Self {
        Self {
            phase: SyncPhase::Idle,
            gap_check: None,
            counts_known: false,
            counts_asked: Instant::now(),
            behind: false,
            empty_dumps: 0,
        }
    }

    async fn start(&mut self, sender: &OscSender, daemon: &DaemonState) {
        self.behind = false;
        self.counts_known = false;
        self.drop_gap_check(daemon);
        self.phase = SyncPhase::Counts;
        daemon.mirror_sync().set_out_of_touch(false);
        daemon.mirror_sync().set_unsettled(true);
        // What only the iPad link carries is not in the dump and can't be read
        // again.
        doubt_mirrored(daemon, |addr| addr.parameter.to_gp_osc_suffix().is_none()).await;
        crate::console::snapshot_engine::note_desk_changed(&daemon.console_load_suppression);
        self.ask_counts(sender).await;
    }

    async fn ask_counts(&mut self, sender: &OscSender) {
        self.counts_asked = Instant::now();
        send_system(sender, SystemCommand::ChannelCountsQuery).await;
    }

    async fn ask_dump(&mut self, sender: &OscSender, daemon: &DaemonState) {
        self.drop_gap_check(daemon);
        daemon.mirror_sync().set_unsettled(true);
        send_system(sender, SystemCommand::Resend).await;
        // The progress line. The estimate uses the channel counts just
        // received; the bar fills as values come in and snaps to 100 % when
        // the dump has landed. A running recall keeps the line to itself.
        let progress = &daemon.recall_progress;
        if !(progress.is_active() && progress.kind() == RecallKind::Recall) {
            let total = estimate_expected_param_count(&daemon.state.read().await.config);
            progress.begin(RecallKind::Dump, total);
        }
        self.phase = SyncPhase::Dump(DumpProgress::new(Instant::now()));
    }

    /// The desk gave its channel counts. A repeat of known ones asks nothing.
    async fn on_counts(&mut self, sender: &OscSender, daemon: &DaemonState) {
        if !std::mem::replace(&mut self.counts_known, true) {
            info!("Channel counts received — requesting full state dump");
            self.ask_dump(sender, daemon).await;
        }
    }

    fn on_value(&mut self, addr: &crate::model::parameter::ParameterAddress, daemon: &DaemonState) {
        if let SyncPhase::Dump(dump) = &mut self.phase {
            dump.note(addr, Instant::now());
            // A recall's values are counted by the recall engine on the send
            // side, so only a dump's line advances here.
            if daemon.recall_progress.is_active()
                && daemon.recall_progress.kind() == RecallKind::Dump
            {
                daemon.recall_progress.bump();
            }
        } else if let Some(check) = &mut self.gap_check {
            check.unanswered.remove(addr);
        }
    }

    /// Offline mode: nothing can be sent or heard. The mirror stays unsettled,
    /// on every link, until a dump has followed.
    fn suspend(&mut self, daemon: &DaemonState) {
        self.stop(daemon);
        daemon.mirror_sync().set_unsettled(true);
    }

    /// Stop whatever is running and drop its progress line.
    fn stop(&mut self, daemon: &DaemonState) {
        self.phase = SyncPhase::Idle;
        self.drop_gap_check(daemon);
        daemon.mirror_sync().set_unsettled(false);
        finish_dump_line(daemon);
    }

    /// Stop waiting for what the last dump left out, or a gang would stay
    /// held for a value nobody expects any more.
    fn drop_gap_check(&mut self, daemon: &DaemonState) {
        if self.gap_check.take().is_some() {
            daemon.mirror_sync().give_up_all();
        }
    }

    /// The desk doesn't answer: start over at its first sign of life.
    ///
    /// An iPad link may still be up, and its moves have to go on working. So
    /// the values are in doubt one by one, not the mirror as a whole.
    async fn desk_lost(&mut self, daemon: &DaemonState) {
        self.stop(daemon);
        daemon.mirror_sync().set_out_of_touch(true);
        if !std::mem::replace(&mut self.behind, true) {
            doubt_mirrored(daemon, |_| true).await;
        }
    }

    /// `alive`: the desk answers at present.
    async fn tick(
        &mut self,
        alive: bool,
        sender: &OscSender,
        daemon: &DaemonState,
        cancel: &CancellationToken,
    ) {
        let now = Instant::now();
        if self.gap_check.as_ref().is_some_and(|c| now >= c.due)
            && let Some(check) = self.gap_check.take()
        {
            daemon.mirror_sync().give_up_all();
            report_dump_gaps(&check);
        }

        let waited = now.saturating_duration_since(self.counts_asked);
        match &self.phase {
            SyncPhase::Idle => {}
            SyncPhase::Counts => {
                if waited >= COUNTS_TIMEOUT {
                    warn!("Channel counts not received within 3s — proceeding with resend anyway");
                    self.ask_dump(sender, daemon).await;
                }
            }
            SyncPhase::Dump(dump) => match dump.phase(now) {
                DumpPhase::Running => {}
                DumpPhase::Landed => {
                    self.empty_dumps = 0;
                    let gaps = ask_for_dump_gaps(dump, sender, daemon, cancel).await;
                    self.stop(daemon);
                    self.gap_check = gaps;
                    crate::console::snapshot_engine::note_desk_changed(
                        &daemon.console_load_suppression,
                    );
                }
                DumpPhase::NoShow => {
                    if !alive {
                        self.desk_lost(daemon).await;
                    } else if self.empty_dumps < EMPTY_DUMP_RETRIES {
                        self.empty_dumps += 1;
                        warn!("The desk answers but sent no values — asking again");
                        self.start(sender, daemon).await;
                        return;
                    } else {
                        // Give up, and go by what the desk reports from now on.
                        doubt_mirrored(daemon, |addr| !dump.brought(addr)).await;
                        self.stop(daemon);
                    }
                }
            },
        }

        // The query or its answer got lost, or the desk was still starting.
        // Without the counts, group writes go to the wrong bus numbers.
        if alive && !self.counts_known && waited >= COUNTS_RETRY {
            self.ask_counts(sender).await;
        }
    }
}

/// Mark mirrored values that nothing has confirmed.
pub(super) async fn doubt_mirrored(
    daemon: &DaemonState,
    which: impl Fn(&crate::model::parameter::ParameterAddress) -> bool,
) {
    let state = daemon.state.read().await;
    daemon.mirror_sync().doubt(
        state
            .iter_parameters()
            .map(|(addr, _)| addr)
            .filter(|addr| which(addr))
            .cloned(),
    );
}

/// End the dump's progress line, leaving a recall's alone.
fn finish_dump_line(daemon: &DaemonState) {
    if daemon.recall_progress.is_active() && daemon.recall_progress.kind() == RecallKind::Dump {
        daemon.recall_progress.finish();
    }
}

/// Main state mirror loop.
///
/// Starts by filling the mirror (see [`Resync`]). While running:
///   - Any inbound message updates `last_inbound_at` and clears `unanswered_pings`.
///   - When idle for `IDLE_THRESHOLD`, the loop sends `/console/ping` every `PING_INTERVAL`.
///   - After `MAX_UNANSWERED_PINGS` consecutive pings without a reply, the
///     mirror is filled again as a recovery refresh.
///   - If pings still go unanswered after that, health is `Lost`, and the
///     mirror is filled again as soon as the desk answers.
///   - When Offline mode ends, the mirror is filled again too.
async fn run_loop(
    sender: OscSender,
    mut rx: tokio::sync::mpsc::Receiver<ReceivedOscMessage>,
    daemon: DaemonState,
    cancel: CancellationToken,
) {
    info!("GP OSC state mirror started — querying channel counts before full dump");

    // A bound UDP socket doesn't prove the desk is reachable, so present the
    // link as "Connecting…" (yellow) until the console actually replies. Reset
    // here so a reconnect on a reused state doesn't inherit a stale health.
    set_health(&daemon.state, ConnectionHealth::Connecting).await;
    // Becomes true the first time any inbound message arrives. Until then we
    // never show the optimistic green "Idle" state from the heartbeat below.
    let mut ever_confirmed = false;
    // Channel messages the parser can't place, reported once per kind.
    let mut unplaced = UnplacedReport::default();

    // A layout restored from the show file applies until discovery replaces it.
    publish_bus_layout(&sender, &daemon.state.read().await.config);

    let mut offline = OfflineWatch::default();
    offline.back_online(&daemon.offline_mode);
    let mut resync = Resync::new();
    resync.start(&sender, &daemon).await;

    let mut last_inbound_at = Instant::now();
    let mut last_ping_at: Option<Instant> = None;
    let mut unanswered_pings: u8 = 0;
    let mut recovery_attempted = false;

    let mut param_count_log_interval = time::interval(Duration::from_secs(10));
    let mut tick_interval = time::interval(TICK_INTERVAL);

    loop {
        tokio::select! {
            // Biased: always check cancellation FIRST so a continuous inbound
            // flood (e.g. a snapshot-load echo storm) can never starve the
            // cancel branch and block Disconnect.
            biased;

            _ = cancel.cancelled() => {
                info!("Connection cancelled — shutting down state mirror");
                daemon.recall_progress.finish();
                return;
            }

            // Idle / ping / recovery tick. Ahead of the messages: a desk that
            // never stops sending must not keep a dump from ending.
            _ = tick_interval.tick() => {
                // Picks up a layout the iPad link reported since the last tick.
                publish_bus_layout(&sender, &daemon.state.read().await.config);
                if offline.back_online(&daemon.offline_mode) {
                    info!("Back online — reading the desk's state again");
                    resync.start(&sender, &daemon).await;
                    // The pings sent while offline never left, and whether
                    // the desk is there has to be seen again.
                    unanswered_pings = 0;
                    recovery_attempted = false;
                    last_inbound_at = Instant::now();
                    last_ping_at = None;
                    ever_confirmed = false;
                    set_health(&daemon.state, ConnectionHealth::Connecting).await;
                } else if daemon.offline_mode.load(Ordering::Relaxed) {
                    resync.suspend(&daemon);
                } else {
                    let alive = ever_confirmed && unanswered_pings == 0;
                    resync.tick(alive, &sender, &daemon, &cancel).await;
                }

                let now = Instant::now();
                if now.duration_since(last_inbound_at) >= IDLE_THRESHOLD {
                    // Time to ping?
                    let ping_due = match last_ping_at {
                        None => true,
                        Some(t) => now.duration_since(t) >= PING_INTERVAL,
                    };
                    if ping_due {
                        // Bookkeeping: this ping is "unanswered" until inbound traffic arrives.
                        unanswered_pings = unanswered_pings.saturating_add(1);
                        last_ping_at = Some(now);
                        debug!(unanswered_pings, "GP OSC idle — sending /console/ping");
                        send_system(&sender, SystemCommand::Ping).await;
                        // A desk that leaves pings unanswered may still answer
                        // this. Without it, a quiet desk of that kind is sent
                        // for a full dump over and over, holding the gangs.
                        if unanswered_pings >= 2 {
                            send_system(&sender, SystemCommand::ChannelCountsQuery).await;
                        }

                        if unanswered_pings >= MAX_UNANSWERED_PINGS {
                            if !recovery_attempted {
                                warn!(
                                    unanswered_pings,
                                    "GP OSC unresponsive — asking for the full state again"
                                );
                                resync.start(&sender, &daemon).await;
                                recovery_attempted = true;
                                unanswered_pings = 0; // re-arm; new pings count fresh
                                set_health(&daemon.state, ConnectionHealth::Stale).await;
                            } else {
                                warn!("GP OSC still unresponsive after recovery resend — marking link Lost");
                                set_health(&daemon.state, ConnectionHealth::Lost).await;
                                resync.desk_lost(&daemon).await;
                            }
                        } else if recovery_attempted {
                            // Stale until the desk says something: green again
                            // here unlocked the monitors of a dead desk.
                        } else if ever_confirmed {
                            // Pinging but threshold not yet hit. Only an
                            // established link earns the optimistic green
                            // "Idle"; a link that has never replied stays
                            // yellow "Connecting…".
                            set_health(&daemon.state, ConnectionHealth::Idle).await;
                        } else {
                            set_health(&daemon.state, ConnectionHealth::Connecting).await;
                        }
                    }
                }
            }

            // Process incoming OSC messages
            msg = rx.recv() => {
                // The receive loop only stops when cancelled; if it ever ends
                // otherwise, say so rather than keep running deaf (audit M9).
                let Some(msg) = msg else {
                    warn!("GP OSC receive loop ended — marking link Lost");
                    set_health(&daemon.state, ConnectionHealth::Lost).await;
                    resync.stop(&daemon);
                    return;
                };
                let back_online = offline.back_online(&daemon.offline_mode);
                if daemon.offline_mode.load(Ordering::Relaxed) {
                    debug!(path = %msg.path, "Inbound OSC dropped (offline mode)");
                    continue;
                }
                // Before the message is processed, so that a value in it is
                // taken as part of the new picture and not as a move away from
                // the old one.
                if back_online || resync.behind {
                    info!(back_online, "Reading the desk's state again");
                    resync.start(&sender, &daemon).await;
                }

                let mix_types = {
                    let s = daemon.state.read().await;
                    if s.config.mix_output_types.is_empty() { None } else { Some(s.config.mix_output_types.clone()) }
                };
                let parsed = parse::parse_gp_osc_with_config(&msg.path, &msg.args, mix_types.as_deref());
                if matches!(parsed, ParsedOscMessage::Unknown(_)) {
                    unplaced.note(&msg, mix_types.as_deref());
                }
                process_message(&parsed, &daemon, &sender).await;
                match &parsed {
                    ParsedOscMessage::ParameterUpdate(addr, _) => resync.on_value(addr, &daemon),
                    ParsedOscMessage::ChannelCounts { .. } | ParsedOscMessage::DiscoveryCount { .. } => {
                        resync.on_counts(&sender, &daemon).await;
                    }
                    _ => {}
                }

                // Any inbound traffic counts as "alive": reset idle/ping bookkeeping.
                last_inbound_at = Instant::now();
                last_ping_at = None;
                unanswered_pings = 0;
                recovery_attempted = false;
                ever_confirmed = true;
                set_health(&daemon.state, ConnectionHealth::Connected).await;
            }

            // Periodically log state mirror size
            _ = param_count_log_interval.tick() => {
                let count = daemon.state.read().await.parameter_count();
                debug!(count, "State mirror parameter count");
            }

        }
    }
}

/// Send a system command, logging any send errors but not failing the loop.
async fn send_system(sender: &OscSender, cmd: SystemCommand) {
    let path = cmd.path().to_string();
    let args = cmd.args();
    if let Err(e) = sender.send(&path, args).await {
        warn!(path = %path, error = %e, "Failed to send GP OSC system command");
    }
}

/// Publish the config's aux/group bus split to the GP sender, whose clones
/// number every outbound bus write with it (audit H1). Called at start-up,
/// when channel counts arrive, and on every tick, which also picks up a
/// layout reported over the iPad link.
fn publish_bus_layout(sender: &OscSender, config: &crate::model::config::ConsoleConfig) {
    if sender.bus_layout().set(&config.mix_output_types) {
        info!(layout = ?config.mix_output_types, "GP bus layout updated");
    }
}

/// Most values asked for one by one after a dump. A dump that left out more
/// than this didn't skip a channel, it failed: the idle check's recovery
/// resend is the answer to that, not hundreds of queries.
const GAP_QUERY_LIMIT: usize = 400;
/// Time between two queries, so a few hundred don't leave as one burst.
const GAP_QUERY_PACE: Duration = Duration::from_millis(5);
/// How long after the last query the answers are counted.
const GAP_QUERY_SETTLE: Duration = Duration::from_secs(2);

/// Queries sent for what a dump left out, and when to count the answers.
struct GapCheck {
    asked: usize,
    unanswered: std::collections::HashSet<crate::model::parameter::ParameterAddress>,
    due: Instant,
}

/// Ask the desk, one address at a time, for the values the dump that just
/// ended should have brought and didn't (see [`dump_gaps`]). The queries go
/// out from a task of their own, paced, so the loop keeps reading the
/// answers; they stop with the connection.
///
/// [`dump_gaps`]: crate::console::dump_gaps
async fn ask_for_dump_gaps(
    dump: &DumpProgress,
    sender: &OscSender,
    daemon: &DaemonState,
    cancel: &CancellationToken,
) -> Option<GapCheck> {
    use crate::console::dump_gaps;

    let mut missing =
        dump_gaps::missing_after_dump(&*daemon.state.read().await, |addr| dump.brought(addr));
    let found = missing.len();
    missing.truncate(GAP_QUERY_LIMIT);
    // Values from before that the dump did not bring may only be late. They
    // are waited for like the ones asked for, and in doubt after that.
    let late: Vec<_> = daemon
        .state
        .read()
        .await
        .iter_parameters()
        .map(|(addr, _)| addr)
        .filter(|addr| addr.parameter.to_gp_osc_suffix().is_some() && !dump.brought(addr))
        .cloned()
        .collect();
    let layout = sender.bus_layout().get();
    let queries: Vec<String> = missing
        .iter()
        .filter_map(|addr| crate::osc::encode::encode_parameter_query(addr, layout.as_deref()))
        .map(|(path, _)| path)
        .collect();
    let any_late = !late.is_empty();
    daemon
        .mirror_sync()
        .await_values(missing.iter().cloned().chain(late));
    if found == 0 {
        info!("State dump complete: nothing missing");
        return any_late.then(|| GapCheck {
            asked: 0,
            unanswered: Default::default(),
            due: Instant::now() + GAP_QUERY_SETTLE,
        });
    }
    info!(
        missing = found,
        asking = queries.len(),
        "State dump left values out; asking the desk for them: {}",
        dump_gaps::summarize(&missing)
    );

    let due = Instant::now() + GAP_QUERY_PACE * queries.len() as u32 + GAP_QUERY_SETTLE;
    let sender = sender.clone();
    let cancel = cancel.clone();
    tokio::spawn(async move {
        for path in queries {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = time::sleep(GAP_QUERY_PACE) => {}
            }
            if let Err(e) = sender.send(&path, Vec::new()).await {
                warn!(path = %path, error = %e, "Failed to send GP OSC query");
            }
        }
    });
    Some(GapCheck {
        asked: missing.len(),
        unanswered: missing.into_iter().collect(),
        due,
    })
}

/// Log how many of the values asked for after a dump the desk supplied.
fn report_dump_gaps(check: &GapCheck) {
    if check.asked == 0 {
        return;
    }
    let answered = check.asked - check.unanswered.len();
    if check.unanswered.is_empty() {
        info!(answered, "The desk supplied every value the dump left out");
    } else {
        let unanswered: Vec<_> = check.unanswered.iter().cloned().collect();
        warn!(
            answered,
            unanswered = unanswered.len(),
            "The desk did not supply these values when asked: {}",
            crate::console::dump_gaps::summarize(&unanswered)
        );
    }
}

/// Most distinct unknown-parameter reports per connection. Channel-number
/// reports are bounded by the number space (0–255) instead.
const UNPLACED_PARAMETER_REPORTS: usize = 64;

/// Reports inbound `/channel/…` messages the parser could not place, once per
/// kind and connection.
///
/// They only went to `trace`, so a desk that numbers a channel type
/// differently from our table lost every such message without a word: the
/// matrices sat on 100–107 for months while we listened on 120–127 (OSC field
/// note 14). Logged at `info`, so a release build's log file has them.
#[derive(Default)]
struct UnplacedReport {
    channels: std::collections::HashSet<String>,
    parameters: std::collections::HashSet<String>,
}

impl UnplacedReport {
    fn note(&mut self, msg: &ReceivedOscMessage, mix_output_types: Option<&[bool]>) {
        let Some(unplaced) = Unplaced::of(&msg.path, mix_output_types) else {
            return;
        };
        let reason = unplaced.to_string();
        let first = match unplaced {
            Unplaced::Channel(_) => self.channels.insert(reason.clone()),
            Unplaced::Parameter(_) | Unplaced::Argument(_) => {
                self.parameters.len() < UNPLACED_PARAMETER_REPORTS
                    && self.parameters.insert(reason.clone())
            }
        };
        if first {
            info!(
                path = %msg.path,
                args = %crate::osc::client::format_osc_args(&msg.args),
                %reason,
                "GP OSC message not understood (reported once per kind)"
            );
        }
    }
}

/// Why a `/channel/{n}/{parameter}` message was not understood.
#[derive(Debug, PartialEq, Eq)]
enum Unplaced<'a> {
    /// No channel has this GP OSC number (under the current bus layout).
    Channel(&'a str),
    /// The channel is known, the parameter isn't.
    Parameter(&'a str),
    /// Both are known: the argument was missing or of the wrong type.
    Argument(&'a str),
}

impl<'a> Unplaced<'a> {
    /// Classify a path the parser returned as unknown; `None` for anything
    /// that isn't a channel parameter.
    fn of(path: &'a str, mix_output_types: Option<&[bool]>) -> Option<Self> {
        use crate::model::channel::ChannelId;
        use crate::model::parameter::ParameterPath;

        let (number, suffix) = path.strip_prefix("/channel/")?.split_once('/')?;
        let channel = number
            .parse::<u8>()
            .ok()
            .and_then(|n| ChannelId::from_gp_osc_number_with_config(n, mix_output_types));
        Some(match channel {
            // One report for every non-numeric "number", so they stay bounded.
            None if number.parse::<u8>().is_err() => Unplaced::Channel("not a number"),
            None => Unplaced::Channel(number),
            Some(_) if ParameterPath::from_gp_osc_suffix(suffix).is_none() => {
                Unplaced::Parameter(suffix)
            }
            Some(_) => Unplaced::Argument(suffix),
        })
    }
}

impl std::fmt::Display for Unplaced<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unplaced::Channel(n) => write!(f, "no channel has GP OSC number {n}"),
            Unplaced::Parameter(p) => write!(f, "unknown parameter '{p}'"),
            Unplaced::Argument(p) => write!(f, "unexpected argument for '{p}'"),
        }
    }
}

/// Update the connection-health field on shared state.
async fn set_health(state: &Arc<RwLock<ConsoleState>>, health: ConnectionHealth) {
    let mut s = state.write().await;
    if s.health != health {
        debug!(?health, "GP OSC connection health changed");
        s.health = health;
    }
}

/// Expected GP-OSC parameter count for the connection dump — the denominator
/// for the progress line. Sums, per channel type, the channel count × the number
/// of *GP-OSC-reachable* applicable paths (those with a `to_gp_osc_suffix`),
/// i.e. exactly the parameters the console floods back on `/console/resend`.
/// iPad-only paths are excluded because they don't arrive on this link, so the
/// bar tracks real progress instead of under-filling and snapping at the end.
/// It can still be a few percent off (e.g. mono channels omit balance/width);
/// the 0.99 cap + plateau-snap on the UI side absorb the remainder.
fn estimate_expected_param_count(config: &crate::model::config::ConsoleConfig) -> usize {
    use crate::model::channel::ChannelId;
    use crate::model::parameter::ParameterPath;
    let aux = config.aux_output_count;
    let grp = config.group_output_count;
    let mtx = config.matrix_output_count;
    let per = |ch: &ChannelId| {
        ParameterPath::applicable_to(ch, aux, grp, mtx)
            .iter()
            .filter(|p| p.to_gp_osc_suffix().is_some())
            .count()
    };
    config.input_channel_count as usize * per(&ChannelId::Input(1))
        + config.aux_output_count as usize * per(&ChannelId::Aux(1))
        + config.group_output_count as usize * per(&ChannelId::Group(1))
        + config.matrix_output_count as usize * per(&ChannelId::Matrix(1))
        + config.addressable_master_count() as usize * per(&ChannelId::Master(1))
        + config.control_group_count as usize * per(&ChannelId::ControlGroup(1))
        + config.graphic_eq_count as usize * per(&ChannelId::GraphicEq(1))
        + config.matrix_input_count as usize * per(&ChannelId::MatrixInput(1))
}

/// Process a parsed GP OSC message — update state mirror, propagate gangs, record macros.
async fn process_message(parsed: &ParsedOscMessage, daemon: &DaemonState, sender: &OscSender) {
    match parsed {
        ParsedOscMessage::ParameterUpdate(addr, value) => {
            // Full shared side-effect chain: mirror update, dirty screening,
            // operator-override detection, gang + pan-link propagation,
            // macro-learn capture. See `console::inbound`.
            inbound::apply_inbound_parameter(daemon, addr, value, InboundSource::GpOsc).await;
        }
        ParsedOscMessage::Pong => {
            debug!("Received /console/pong");
            // Health/idle bookkeeping is handled in run_loop on any inbound message.
        }
        ParsedOscMessage::Ping => {
            // The console doesn't normally ping us, but reply if it ever does.
            debug!("Received /console/ping — replying with /console/pong");
            send_system(sender, SystemCommand::Pong).await;
        }
        ParsedOscMessage::ChannelCounts {
            inputs,
            aux,
            groups,
            control_groups,
            matrices,
            master,
        } => {
            info!(
                inputs,
                aux,
                groups,
                control_groups,
                matrices,
                master,
                "Received /console/channel/counts — applying to config"
            );
            let mut s = daemon.state.write().await;
            apply_channel_counts(
                &mut s.config,
                *inputs,
                *aux,
                *groups,
                *control_groups,
                *matrices,
                *master,
            );
            publish_bus_layout(sender, &s.config);
        }
        ParsedOscMessage::DiscoveryCount {
            channel_type,
            count,
        } => {
            debug!(
                channel_type,
                count, "Per-type channel count (back-compat path)"
            );
            let mut s = daemon.state.write().await;
            crate::console::discovery::apply_channel_count(&mut s.config, channel_type, *count);
            publish_bus_layout(sender, &s.config);
        }
        ParsedOscMessage::CurrentSnapshot(row) => {
            // The desk reported (or echoed) a snapshot load. Normalize the wire
            // value back to the app's STORED 1-based base so the mirror,
            // suppression map, and follow dispatcher all speak one base. With
            // the default offset of 0 this is a no-op; see
            // `CONSOLE_SNAPSHOT_WIRE_OFFSET` for how to confirm the desk's base.
            let stored = *row - crate::console::snapshot_engine::CONSOLE_SNAPSHOT_WIRE_OFFSET;
            // Logged at info so the operator can read the desk's wire base
            // straight from the app log when calibrating Console→App follow.
            info!(wire = *row, stored, "Console current-snapshot (GP OSC)");
            // A snapshot is loading on the desk (our own fire, or a desk-driven
            // load): arm the suppression window so the resulting parameter
            // flood isn't gang/pan-propagated back at the console.
            crate::console::snapshot_engine::arm_console_load(&daemon.console_load_suppression);
            let changed = {
                let mut s = daemon.state.write().await;
                let prev = s.current_console_snapshot;
                s.current_console_snapshot = Some(stored);
                prev != Some(stored)
            };
            if changed {
                if let Some(tx) = &daemon.console_snapshot_tx {
                    let _ = tx.try_send(stored);
                }
            }
        }
        ParsedOscMessage::Unknown(path) => {
            tracing::trace!(path, "Unknown OSC message");
        }
    }
}

/// Builders for tests in this crate that need a wired-up [`DaemonState`].
///
/// Lives here because `DaemonState` does, and it is shared by the inbound
/// chain's tests and the Pad connection's.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::model::state::ConsoleState;

    /// A `DaemonState` around an existing console-state handle, with real (if
    /// unconnected) engines behind it. Sends go to a loopback port nobody
    /// listens on — enough for anything that only inspects the mirror.
    pub async fn daemon_with_state(state: Arc<RwLock<ConsoleState>>) -> DaemonState {
        let client = crate::osc::client::OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (sender, _rx) = client.into_parts();

        let gang_manager = Arc::new(RwLock::new(GangManager::new()));
        let dirty_tracker = Arc::new(RwLock::new(DirtyTracker::new()));
        DaemonState {
            state: state.clone(),
            macro_manager: Arc::new(RwLock::new(MacroManager::new())),
            gang_engine: Arc::new(RwLock::new(GangEngine::new(state.clone(), sender.clone()))),
            gang_manager: gang_manager.clone(),
            pan_link_engine: Arc::new(RwLock::new(PanLinkEngine::new(
                state,
                sender,
                Arc::new(RwLock::new(
                    crate::model::pan_link::PanLinkBindings::default(),
                )),
                dirty_tracker.clone(),
                gang_manager,
            ))),
            dirty_tracker,
            offline_mode: Arc::new(AtomicBool::new(false)),
            recall_progress: Arc::new(crate::model::recall_progress::RecallProgress::new()),
            last_received: Arc::new(RwLock::new(None)),
            console_snapshot_tx: None,
            console_load_suppression: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            automation_override: None,
            sent_log: SentLog::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unplaced_messages_are_classified() {
        // Nothing lives past the master (channel 120).
        assert_eq!(
            Unplaced::of("/channel/125/name", None),
            Some(Unplaced::Channel("125"))
        );
        assert_eq!(
            Unplaced::of("/channel/abc/name", None),
            Some(Unplaced::Channel("not a number"))
        );
        // CG 1 is channel 110: only its parameter can be at fault.
        assert_eq!(
            Unplaced::of("/channel/110/colour", None),
            Some(Unplaced::Parameter("colour"))
        );
        assert_eq!(
            Unplaced::of("/channel/110/name", None),
            Some(Unplaced::Argument("name"))
        );
        // A bus past the end of the layout has no channel.
        let two_buses = [true, false];
        assert_eq!(
            Unplaced::of("/channel/72/fader", Some(&two_buses)),
            Some(Unplaced::Channel("72"))
        );
        assert_eq!(Unplaced::of("/console/unheard_of", None), None);
    }

    #[test]
    fn unplaced_messages_are_reported_once_per_kind() {
        let msg = |path: &str| ReceivedOscMessage {
            path: path.into(),
            args: vec![],
        };
        let mut report = UnplacedReport::default();
        report.note(&msg("/channel/125/name"), None);
        report.note(&msg("/channel/125/fader"), None);
        report.note(&msg("/channel/126/name"), None);
        assert_eq!(report.channels.len(), 2);

        for n in 0..(UNPLACED_PARAMETER_REPORTS + 10) {
            report.note(&msg(&format!("/channel/1/odd{n}")), None);
        }
        assert_eq!(report.parameters.len(), UNPLACED_PARAMETER_REPORTS);
        // Channel reports aren't crowded out by parameter ones.
        report.note(&msg("/channel/127/name"), None);
        assert_eq!(report.channels.len(), 3);
    }

    #[test]
    fn dump_estimate_counts_only_gp_osc_paths_and_is_realistic() {
        use crate::model::config::ConsoleConfig;
        // The 60-in / 24-mix (10 aux + 14 group) extension reports 11737 GP-mode
        // params on the real desk; our estimate should land close to that.
        let mut cfg = ConsoleConfig::default();
        cfg.input_channel_count = 60;
        cfg.aux_output_count = 10;
        cfg.group_output_count = 14;
        cfg.matrix_output_count = 8;
        cfg.control_group_count = 10;
        cfg.graphic_eq_count = 16;
        cfg.matrix_input_count = 10;
        let est = estimate_expected_param_count(&cfg);
        // Within ~15% of the desk-reported 11737 (mono channels omit a few
        // params, hence the band rather than an exact match).
        assert!(
            (10_000..=13_500).contains(&est),
            "dump estimate {est} not close to the desk-reported 11737"
        );
    }

    // ── A desk on loopback behind the real run_loop ──

    use crate::model::channel::ChannelId;
    use crate::model::config::ConsoleConfig;
    use crate::model::gang::GangGroup;
    use crate::model::parameter::{
        ParameterAddress, ParameterPath, ParameterSection, ParameterValue,
    };
    use crate::osc::client::OscClient;
    use rosc::{OscMessage, OscPacket, OscType};
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use tokio::net::UdpSocket;

    #[derive(Default)]
    struct DeskInner {
        powered: bool,
        app: Option<SocketAddr>,
        values: BTreeMap<String, f32>,
        /// Every request that reached a powered desk without arguments.
        requests: Vec<String>,
        /// Every value write that reached a powered desk.
        writes: Vec<(String, f32)>,
    }

    /// Stands in for an S21 on GP OSC: answers counts, ping and resend, takes
    /// writes without echoing them.
    #[derive(Clone)]
    struct FakeDesk {
        socket: Arc<UdpSocket>,
        inner: Arc<Mutex<DeskInner>>,
    }

    impl FakeDesk {
        async fn start(powered: bool, values: &[(ParameterAddress, f32)]) -> Self {
            let desk = Self {
                socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                inner: Arc::new(Mutex::new(DeskInner {
                    powered,
                    // Enough other channels for the dump to look like one.
                    values: (3..=48)
                        .flat_map(|n| {
                            [
                                (input(n, ParameterPath::Fader), -10.0),
                                (input(n, ParameterPath::Pan), 0.0),
                            ]
                        })
                        .chain(values.iter().cloned())
                        .map(|(a, v)| (path_of(&a), v))
                        .collect(),
                    ..Default::default()
                })),
            };
            let d = desk.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok((n, from)) = d.socket.recv_from(&mut buf).await {
                    let (_, packet) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
                    let OscPacket::Message(msg) = packet else {
                        continue;
                    };
                    let replies = d.inner.lock().unwrap().handle(from, msg);
                    for (path, args) in replies {
                        d.send(from, &path, args).await;
                    }
                }
            });
            desk
        }

        async fn send(&self, to: SocketAddr, path: &str, args: Vec<OscType>) {
            let packet = OscPacket::Message(OscMessage {
                addr: path.into(),
                args,
            });
            let bytes = rosc::encoder::encode(&packet).unwrap();
            self.socket.send_to(&bytes, to).await.unwrap();
        }

        /// The operator moves a control on the desk.
        async fn operator_moves(&self, addr: &ParameterAddress, value: f32) {
            let path = path_of(addr);
            let app = {
                let mut inner = self.inner.lock().unwrap();
                inner.values.insert(path.clone(), value);
                inner.app.expect("the app has spoken to the desk")
            };
            self.send(app, &path, vec![OscType::Float(value)]).await;
        }

        fn value(&self, addr: &ParameterAddress) -> f32 {
            self.inner.lock().unwrap().values[&path_of(addr)]
        }

        fn writes(&self) -> Vec<(String, f32)> {
            self.inner.lock().unwrap().writes.clone()
        }

        fn requests(&self, path: &str) -> usize {
            let inner = self.inner.lock().unwrap();
            inner.requests.iter().filter(|p| *p == path).count()
        }
    }

    impl DeskInner {
        fn handle(&mut self, from: SocketAddr, msg: OscMessage) -> Vec<(String, Vec<OscType>)> {
            if !self.powered {
                return vec![];
            }
            self.app = Some(from);
            if let Some(OscType::Float(v)) = msg.args.first() {
                self.values.insert(msg.addr.clone(), *v);
                self.writes.push((msg.addr, *v));
                return vec![];
            }
            self.requests.push(msg.addr.clone());
            match msg.addr.as_str() {
                "/console/channel/counts" => vec![(
                    msg.addr,
                    // 10 auxes: not the app's default split of 8.
                    [48, 10, 8, 10, 8, 1].map(OscType::Int).to_vec(),
                )],
                "/console/ping" => vec![("/console/pong".into(), vec![])],
                "/console/resend" => self
                    .values
                    .iter()
                    .map(|(p, v)| (p.clone(), vec![OscType::Float(*v)]))
                    .collect(),
                _ => vec![],
            }
        }
    }

    fn input(n: u16, parameter: ParameterPath) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(n),
            parameter,
        }
    }

    fn path_of(addr: &ParameterAddress) -> String {
        crate::osc::encode::encode_parameter(addr, &ParameterValue::Float(0.0))
            .unwrap()
            .0
    }

    /// Everything the GUI wires for a GP link, aimed at `desk`: the engines
    /// share the connection's sender. Optionally a Relative gang of Input 1
    /// and 2, and Input 1's pan linked to aux 1.
    async fn connect_to(
        desk: &FakeDesk,
        gang_paused: Option<bool>,
        pan_link: bool,
    ) -> (DaemonState, OscSender, CancellationToken) {
        let state = Arc::new(RwLock::new(ConsoleState::new(ConsoleConfig::default())));
        let mut daemon = test_support::daemon_with_state(state.clone()).await;
        let cancel = CancellationToken::new();
        let client = OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            desk.socket.local_addr().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (mut sender, rx) = client.into_parts_with_log(None, cancel.clone());
        sender.set_offline_flag(daemon.offline_mode.clone());
        daemon.gang_engine = Arc::new(RwLock::new(GangEngine::new(state.clone(), sender.clone())));
        let mut bindings = crate::model::pan_link::PanLinkBindings::default();
        if pan_link {
            bindings.set_active(1, 1, true);
        }
        daemon.pan_link_engine = Arc::new(RwLock::new(PanLinkEngine::new(
            state,
            sender.clone(),
            Arc::new(RwLock::new(bindings)),
            daemon.dirty_tracker.clone(),
            daemon.gang_manager.clone(),
        )));
        if let Some(paused) = gang_paused {
            let mut gang = GangGroup::new(
                "pair".into(),
                vec![ChannelId::Input(1), ChannelId::Input(2)],
                [ParameterSection::FaderMutePan].into(),
            );
            assert_eq!(gang.mode, crate::model::gang::GangMode::Relative);
            gang.paused = paused;
            daemon.gang_manager.write().await.add_group(gang);
        }
        ConnectionManager::connect_from_parts(sender.clone(), rx, daemon.clone(), cancel.clone());
        (daemon, sender, cancel)
    }

    /// Audit console-link-12: until the counts reply, a known bus layout is
    /// used and not the default one of 8 auxes.
    #[tokio::test]
    async fn buses_heard_before_the_counts_follow_the_known_layout() {
        let config = ConsoleConfig {
            mix_output_types: (0..24).map(|i| i < 10).collect(),
            ..Default::default()
        };
        let state = Arc::new(RwLock::new(ConsoleState::new(config)));
        let daemon = test_support::daemon_with_state(state).await;
        // A desk that never gives its counts.
        let desk = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            desk.local_addr().unwrap(),
            None,
        )
        .await
        .unwrap();
        let cancel = CancellationToken::new();
        let (sender, rx) = client.into_parts_with_log(None, cancel.clone());
        ConnectionManager::connect_from_parts(sender, rx, daemon.clone(), cancel.clone());

        let (_, app) = desk.recv_from(&mut [0u8; 256]).await.unwrap();
        let aux9 = ChannelId::from_gp_osc_number_with_config(78, None);
        assert_ne!(aux9, Some(ChannelId::Aux(9)), "the default split");
        let packet = OscPacket::Message(OscMessage {
            addr: "/channel/78/fader".into(),
            args: vec![OscType::Float(-7.0)],
        });
        desk.send_to(&rosc::encoder::encode(&packet).unwrap(), app)
            .await
            .unwrap();
        wait_health(&daemon, ConnectionHealth::Connected, 2).await;
        let addr = ParameterAddress {
            channel: ChannelId::Aux(9),
            parameter: ParameterPath::Fader,
        };
        assert_eq!(mirrored(&daemon, &addr).await, Some(-7.0));
        cancel.cancel();
    }

    async fn mirrored(daemon: &DaemonState, addr: &ParameterAddress) -> Option<f32> {
        match daemon.state.read().await.get(addr) {
            Some(ParameterValue::Float(v)) => Some(*v),
            _ => None,
        }
    }

    /// Wait (up to `secs`) until the link has this health.
    async fn wait_health(daemon: &DaemonState, health: ConnectionHealth, secs: u64) {
        let started = Instant::now();
        while daemon.state.read().await.health != health {
            assert!(
                started.elapsed() < Duration::from_secs(secs),
                "setup: the link never became {health:?}"
            );
            time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait until the app has asked for the dump, then let it land.
    async fn dump_lands(desk: &FakeDesk, daemon: &DaemonState) {
        let started = Instant::now();
        while desk.requests("/console/resend") == 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "no resend");
            time::sleep(Duration::from_millis(20)).await;
        }
        while daemon.mirror_sync().is_unsettled() {
            assert!(started.elapsed() < Duration::from_secs(10), "no end");
            time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Audit ganging-macros-1: the dump the app asks for on connect isn't an
    /// operator move, so a gang must not answer it by writing to the desk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_dump_does_not_move_ganged_faders() {
        let (f1, f2) = (
            input(1, ParameterPath::Fader),
            input(2, ParameterPath::Fader),
        );
        let levels = [(f1.clone(), -5.0), (f2.clone(), -20.0)];

        // Control: the same dump with the gang paused writes nothing.
        let desk = FakeDesk::start(true, &levels).await;
        let (daemon, _tx, cancel) = connect_to(&desk, Some(true), false).await;
        dump_lands(&desk, &daemon).await;
        assert_eq!(desk.writes(), vec![], "control");
        assert_eq!(mirrored(&daemon, &f1).await, Some(-5.0), "control");
        assert_eq!(mirrored(&daemon, &f2).await, Some(-20.0), "control");
        cancel.cancel();

        let desk = FakeDesk::start(true, &levels).await;
        let (daemon, _tx, cancel) = connect_to(&desk, Some(false), false).await;
        dump_lands(&desk, &daemon).await;
        cancel.cancel();
        assert_eq!(
            (desk.writes(), desk.value(&f1), desk.value(&f2)),
            (vec![], -5.0, -20.0),
            "nobody touched the desk: (writes received, In1, In2)"
        );
    }

    /// Audit ganging-macros-1, pan link: nor may the dump overwrite the send
    /// pans of bound auxes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_dump_does_not_overwrite_linked_send_pans() {
        let (pan, send_pan) = (
            input(1, ParameterPath::Pan),
            input(1, ParameterPath::SendPan(1)),
        );
        let pans = [(pan.clone(), 0.3), (send_pan.clone(), -0.7)];

        let desk = FakeDesk::start(true, &pans).await;
        let (daemon, _tx, cancel) = connect_to(&desk, None, false).await;
        dump_lands(&desk, &daemon).await;
        assert_eq!(desk.writes(), vec![], "control: no binding");
        cancel.cancel();

        let desk = FakeDesk::start(true, &pans).await;
        let (daemon, _tx, cancel) = connect_to(&desk, None, true).await;
        dump_lands(&desk, &daemon).await;
        cancel.cancel();
        assert_eq!(
            (desk.writes(), desk.value(&send_pan)),
            (vec![], -0.7),
            "nobody touched the desk: (writes received, In1 aux 1 send pan)"
        );
    }

    /// Audit ganging-macros-2: drift while Offline must not be applied to the
    /// siblings by the first move after going back Online. The toggle in
    /// `app.rs` only stores the flag, as here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_drift_is_not_pushed_to_ganged_siblings() {
        let (f1, f2) = (
            input(1, ParameterPath::Fader),
            input(2, ParameterPath::Fader),
        );
        let desk = FakeDesk::start(true, &[(f1.clone(), -20.0), (f2.clone(), -20.0)]).await;
        let (daemon, _tx, cancel) = connect_to(&desk, Some(false), false).await;
        dump_lands(&desk, &daemon).await;
        let settle = || time::sleep(Duration::from_millis(400));

        // Control: online, a 0.5 dB move takes the sibling 0.5 dB along.
        desk.operator_moves(&f1, -19.5).await;
        settle().await;
        assert_eq!(desk.value(&f2), -19.5, "control");

        daemon.offline_mode.store(true, Ordering::Relaxed);
        desk.operator_moves(&f1, 0.0).await;
        settle().await;
        assert_eq!(desk.value(&f2), -19.5, "control: nothing sent offline");
        let resends = desk.requests("/console/resend");
        daemon.offline_mode.store(false, Ordering::Relaxed);
        // The app notices within a second and reads the desk again.
        time::sleep(Duration::from_millis(1_200)).await;
        dump_lands(&desk, &daemon).await;
        let mirror_after_online = mirrored(&daemon, &f1).await;
        let new_resends = desk.requests("/console/resend") - resends;

        desk.operator_moves(&f1, 0.5).await;
        settle().await;
        cancel.cancel();
        let in2 = desk.value(&f2);
        assert!(
            (in2 - -19.0).abs() < 0.11,
            "In1 was nudged 0.5 dB, so In2 should go from -19.5 to -19.0; the desk has {in2} \
             (In1 mirror after going online {mirror_after_online:?}, desk had 0.0; \
             resends since: {new_resends})"
        );
    }

    /// What the app knows some time after the dot has turned green again.
    async fn state_after_desk_returns(desk: &FakeDesk, daemon: &DaemonState) -> (usize, usize) {
        // Once in doubt it isn't called live again: that unlocked the monitors
        // of a dead desk for a few seconds.
        let (started, mut stale) = (Instant::now(), false);
        loop {
            let health = daemon.state.read().await.health;
            if health == ConnectionHealth::Lost {
                break;
            }
            stale |= health == ConnectionHealth::Stale;
            assert!(!stale || !health.is_live(), "{health:?} after Stale");
            assert!(started.elapsed() < Duration::from_secs(30), "never Lost");
            time::sleep(Duration::from_millis(50)).await;
        }
        let before = (
            desk.requests("/console/channel/counts"),
            desk.requests("/console/resend"),
        );
        desk.inner.lock().unwrap().powered = true;
        wait_health(daemon, ConnectionHealth::Connected, 10).await;
        time::sleep(Duration::from_secs(6)).await;
        (
            desk.requests("/console/channel/counts") - before.0,
            desk.requests("/console/resend") - before.1,
        )
    }

    /// Audit console-link-2 (a): the desk is powered on after the app.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn desk_powered_on_late_is_synced() {
        let f1 = input(1, ParameterPath::Fader);
        let group1 = ParameterAddress {
            channel: ChannelId::Group(1),
            parameter: ParameterPath::Fader,
        };
        let group1_path = |tx: &OscSender| {
            let layout = tx.bus_layout().get();
            crate::osc::encode::encode_parameter_with_config(
                &group1,
                &ParameterValue::Float(0.0),
                layout.as_deref(),
            )
            .unwrap()
            .0
        };

        // Control: this desk, on from the start, is mirrored.
        let desk = FakeDesk::start(true, &[(f1.clone(), -7.0)]).await;
        let (daemon, tx, cancel) = connect_to(&desk, None, false).await;
        dump_lands(&desk, &daemon).await;
        assert_eq!(mirrored(&daemon, &f1).await, Some(-7.0), "control");
        assert_eq!(daemon.state.read().await.config.aux_output_count, 10);
        let right_path = group1_path(&tx);
        cancel.cancel();

        let desk = FakeDesk::start(false, &[(f1.clone(), -7.0)]).await;
        let (daemon, tx, cancel) = connect_to(&desk, None, false).await;
        let (counts, resends) = state_after_desk_returns(&desk, &daemon).await;
        cancel.cancel();
        let auxes = daemon.state.read().await.config.aux_output_count;
        assert_eq!(
            (mirrored(&daemon, &f1).await, auxes, group1_path(&tx)),
            (Some(-7.0), 10, right_path),
            "(In1 mirror, aux count, Group 1 write path) with the link Connected for 6 s; \
             pings answered {}, counts queries {counts}, resends {resends} since power-on",
            desk.requests("/console/ping")
        );
    }

    /// Audit console-link-2 (b): the desk drops off mid-show and comes back
    /// with other values.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rebooted_desk_is_resynced() {
        let f1 = input(1, ParameterPath::Fader);
        let desk = FakeDesk::start(true, &[(f1.clone(), -7.0)]).await;
        let (daemon, _tx, cancel) = connect_to(&desk, None, false).await;
        dump_lands(&desk, &daemon).await;
        assert_eq!(mirrored(&daemon, &f1).await, Some(-7.0), "control");

        {
            let mut inner = desk.inner.lock().unwrap();
            inner.powered = false;
            inner.values.insert(path_of(&f1), 0.0);
        }
        let (counts, resends) = state_after_desk_returns(&desk, &daemon).await;
        cancel.cancel();
        assert_eq!(
            mirrored(&daemon, &f1).await,
            Some(0.0),
            "In1 mirror with the link Connected for 6 s; \
             counts queries {counts}, resends {resends} since the desk came back"
        );
    }

    /// The first move after going back Online, before the app has read the
    /// desk again: the old values say nothing about how far it moved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_move_during_the_resync_does_not_reach_the_siblings() {
        let (f1, f2) = (
            input(1, ParameterPath::Fader),
            input(2, ParameterPath::Fader),
        );
        let desk = FakeDesk::start(true, &[(f1.clone(), -20.0), (f2.clone(), -20.0)]).await;
        let (daemon, _tx, cancel) = connect_to(&desk, Some(false), false).await;
        dump_lands(&desk, &daemon).await;

        daemon.offline_mode.store(true, Ordering::Relaxed);
        desk.operator_moves(&f1, 0.0).await;
        time::sleep(Duration::from_millis(200)).await;
        daemon.offline_mode.store(false, Ordering::Relaxed);
        desk.operator_moves(&f1, 0.5).await;
        time::sleep(Duration::from_millis(200)).await;
        assert_eq!(desk.writes(), vec![]);

        // Once it has, the gang works again.
        dump_lands(&desk, &daemon).await;
        desk.operator_moves(&f1, 1.5).await;
        time::sleep(Duration::from_millis(400)).await;
        cancel.cancel();
        assert_eq!(desk.value(&f2), -19.0);
    }

    /// The dump's progress ends, and the gangs come back, although the
    /// operator never stops riding a fader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn riding_a_fader_does_not_hold_the_gangs() {
        let (f1, f2) = (
            input(1, ParameterPath::Fader),
            input(2, ParameterPath::Fader),
        );
        let desk = FakeDesk::start(true, &[(f1.clone(), -20.0), (f2.clone(), -20.0)]).await;
        let (_daemon, _tx, cancel) = connect_to(&desk, Some(false), false).await;
        let started = Instant::now();
        while desk.requests("/console/resend") == 0 {
            time::sleep(Duration::from_millis(20)).await;
        }
        let mut level = -20.0;
        while desk.writes().is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "the gang never came back"
            );
            level += 0.05;
            desk.operator_moves(&f1, level).await;
            time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
        assert!(
            desk.value(&f2) < -19.5,
            "only the moves since: {}",
            desk.value(&f2)
        );
    }

    /// A desk that answers but sends no values yet is asked again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_dump_is_asked_for_again() {
        let desk = FakeDesk::start(true, &[]).await;
        let held = std::mem::take(&mut desk.inner.lock().unwrap().values);
        let (daemon, _tx, cancel) = connect_to(&desk, None, false).await;
        time::sleep(Duration::from_secs(4)).await;
        desk.inner.lock().unwrap().values = held;
        let f3 = input(3, ParameterPath::Fader);
        let started = Instant::now();
        while mirrored(&daemon, &f3).await.is_none() {
            assert!(started.elapsed() < Duration::from_secs(20), "never asked");
            time::sleep(Duration::from_millis(100)).await;
        }
        cancel.cancel();
    }
}
