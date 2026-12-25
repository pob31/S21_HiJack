//! Shared console write path.
//!
//! Sending a parameter to the desk is a two-protocol affair: GP OSC covers
//! the documented command set, and anything GP OSC can't express (analog
//! gain, phantom, GEQ, …) falls back to the reverse-engineered iPad
//! protocol. Every engine routes writes through [`ConsoleTx`] rather than
//! re-implementing the fallback — this is the single place where dialect
//! routing lives, and the seam where Pad-only console families (SD/Quantum)
//! plug in later.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::console::mirror_sync::MirrorSync;
use crate::model::family::{ConsoleProfile, ConsoleSurface, PadWire};
use crate::model::parameter::{ParameterAddress, ParameterValue};
use crate::osc::client::OscSender;
use crate::osc::encode;
use crate::osc::ipad_client::IpadSender;
use crate::osc::ipad_encode;
use tracing::{debug, warn};

/// How long a sent value counts as "ours" when its echo comes back.
/// Comfortably above a LAN round-trip; short enough that an operator
/// re-touching the same parameter isn't mistaken for an echo for long.
const SENT_LOG_WINDOW: Duration = Duration::from_millis(500);

/// Float tolerance when matching an echo against the sent value (the desk
/// may re-quantize floats). Matches the sidecar's echo tolerance.
const SENT_LOG_TOLERANCE: f32 = 0.01;

/// Shared log of recently-sent parameter values.
///
/// The iPad/Pad link echoes every write back at us (GP OSC does not). The
/// inbound side-effect chain (`console::inbound`) consults this log so an
/// echo of our own engine write is not mistaken for an operator move and
/// re-propagated through gangs / pan link / the automation-override
/// registry. Every [`ConsoleTx`] that shares this handle records into it on
/// each successful send.
#[derive(Clone, Default)]
pub struct SentLog {
    inner: Arc<std::sync::Mutex<SentLogInner>>,
    /// Told of every send: the mirror takes over what was sent, so a value
    /// that was in doubt is known again.
    mirror_sync: MirrorSync,
}

#[derive(Default)]
struct SentLogInner {
    /// Every value sent within the window, not only the last: while a fade
    /// runs, or right after one control took over from another, the echo of an
    /// earlier value is still on its way.
    map: HashMap<ParameterAddress, Vec<(ParameterValue, Instant)>>,
    /// When the map was last swept. Sweeping is rate-limited rather than run
    /// per send — see [`SentLog::note_sent`].
    last_prune: Option<Instant>,
}

impl SentLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// The connection's record of which mirrored values can be trusted.
    pub fn mirror_sync(&self) -> &MirrorSync {
        &self.mirror_sync
    }

    /// Record a successful send.
    ///
    /// Expired entries are swept at most once per [`SENT_LOG_WINDOW`], not on
    /// every send. Sweeping is only about bounding memory — [`Self::is_echo`]
    /// re-checks each entry's age, so a stale entry can never produce a false
    /// echo match. Sweeping per send made this O(n) on the outbound hot path,
    /// which a full-scope recall (~11k parameters, sent unpaced) turned into
    /// quadratic work: measurably ~250 ms of added CPU, worse on the ARM
    /// single-board targets headless mode is built for.
    pub fn note_sent(&self, addr: &ParameterAddress, value: &ParameterValue) {
        self.mirror_sync.settle(addr);
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let due = inner
            .last_prune
            .is_none_or(|at| now.duration_since(at) >= SENT_LOG_WINDOW);
        if due {
            inner.map.retain(|_, sent| {
                sent.retain(|(_, at)| now.duration_since(*at) < SENT_LOG_WINDOW);
                !sent.is_empty()
            });
            inner.last_prune = Some(now);
        }
        inner
            .map
            .entry(addr.clone())
            .or_default()
            .push((value.clone(), now));
    }

    /// True if `value` matches a recently-sent value for `addr` — i.e. this
    /// inbound message is (almost certainly) the console echoing our own
    /// write back. The entry is kept until it expires: the same echo can be
    /// observed more than once (e.g. Mode 3 sees both proxy directions).
    pub fn is_echo(&self, addr: &ParameterAddress, value: &ParameterValue) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let Some(sent) = inner.map.get_mut(addr) else {
            return false;
        };
        let Some(k) = sent.iter().rposition(|(sent, at)| {
            now.duration_since(*at) < SENT_LOG_WINDOW && values_match(sent, value)
        }) else {
            return false;
        };
        // The desk echoes in order: the echoes of anything older are past, and
        // the operator may go back to one of those values.
        sent.drain(..k);
        true
    }

    /// Number of retained entries. Test-only visibility into the sweep.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }
}

fn values_match(a: &ParameterValue, b: &ParameterValue) -> bool {
    match (a, b) {
        (ParameterValue::Float(x), ParameterValue::Float(y)) => (x - y).abs() <= SENT_LOG_TOLERANCE,
        _ => a == b,
    }
}

/// What happened to one parameter write. Engines that keep their own
/// bookkeeping (the snapshot engine's sent/skipped counters) match on this;
/// engines that just want a log line use [`ConsoleTx::send_parameter_logged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// Encoded as GP OSC and handed to the socket.
    SentGp,
    /// GP OSC can't express it; encoded via the iPad protocol and handed
    /// to the socket.
    SentPad,
    /// GP OSC encoded it but the socket send failed.
    GpSendFailed,
    /// The iPad dialect encoded it but the socket send failed.
    PadSendFailed,
    /// iPad-only parameter and no iPad sender is wired (Mode 1).
    NoPadSender,
    /// Neither dialect can encode this parameter.
    NoEncoding,
    /// The value was NaN or infinite, so nothing was sent. The parsers drop
    /// these at the edge; this is the backstop for any that slip past
    /// (audit H3).
    NonFinite,
    /// Offline mode is on, so nothing left the app. Not a success: engines
    /// write what they sent into the mirror, and the desk never got this.
    Offline,
}

impl SendOutcome {
    /// True if the message was handed to a sender successfully.
    pub fn is_sent(self) -> bool {
        matches!(self, SendOutcome::SentGp | SendOutcome::SentPad)
    }
}

/// One handle owning both console senders. Clone-cheap (both senders are
/// `Arc`-backed), so spawned tasks (timed recalls, fades) take a clone.
#[derive(Clone)]
pub struct ConsoleTx {
    /// The S-series GP OSC sender. `None` on consoles that have no such
    /// dialect at all — SD and Quantum, where every write goes out on a Pad
    /// surface and no GP socket is even bound.
    gp: Option<OscSender>,
    pad: Option<IpadSender>,
    /// Shared echo log — see [`SentLog`]. `None` until wired (tests, or a
    /// GP-only session where no echoes exist).
    sent_log: Option<SentLog>,
    /// The connected console's profile, supplying the surface and wire quirks
    /// used to encode. Defaults to the S-series profile so an unwired handle
    /// behaves exactly as before.
    profile: Arc<ConsoleProfile>,
}

impl ConsoleTx {
    /// GP OSC only — the iPad sender is wired in later (Mode 2/3) via
    /// [`ConsoleTx::set_pad_sender`].
    pub fn new(gp: OscSender) -> Self {
        Self {
            gp: Some(gp),
            pad: None,
            sent_log: None,
            profile: Arc::new(ConsoleProfile::default()),
        }
    }

    pub fn with_pad(gp: OscSender, pad: Option<IpadSender>) -> Self {
        Self {
            gp: Some(gp),
            pad,
            sent_log: None,
            profile: Arc::new(ConsoleProfile::default()),
        }
    }

    /// A console reached only over a Pad surface, with no GP OSC link — an SD
    /// or Quantum desk. The profile is required here rather than defaulted,
    /// because it is what tells the write path which surface to speak.
    pub fn pad_only(pad: IpadSender, profile: Arc<ConsoleProfile>) -> Self {
        Self {
            gp: None,
            pad: Some(pad),
            sent_log: None,
            profile,
        }
    }

    /// Wire (or unwire) the iPad-protocol sender.
    pub fn set_pad_sender(&mut self, pad: Option<IpadSender>) {
        self.pad = pad;
    }

    /// Attach the shared sent-value log so this handle's writes can be
    /// recognized when the console echoes them back (see [`SentLog`]).
    pub fn set_sent_log(&mut self, log: SentLog) {
        self.sent_log = Some(log);
    }

    /// The connection's record of which mirrored values can be trusted, once
    /// the sent-value log is attached.
    pub fn mirror_sync(&self) -> Option<&MirrorSync> {
        self.sent_log.as_ref().map(SentLog::mirror_sync)
    }

    /// Point this handle at the connected console's profile, so writes use
    /// that family's Pad wire quirks.
    pub fn set_profile(&mut self, profile: Arc<ConsoleProfile>) {
        self.profile = profile;
    }

    /// The profile currently in force.
    pub fn profile(&self) -> &ConsoleProfile {
        &self.profile
    }

    /// Whether offline mode is on. Both senders share one flag.
    pub fn is_offline(&self) -> bool {
        self.gp.as_ref().is_some_and(OscSender::is_offline)
            || self.pad.as_ref().is_some_and(IpadSender::is_offline)
    }

    /// Whether an iPad-protocol sender is wired (Mode 2/3).
    pub fn has_pad(&self) -> bool {
        self.pad.is_some()
    }

    /// The GP OSC sender, for system commands (`/console/resend`, snapshot
    /// fire, ping/pong) that have no typed-parameter form yet. Escape hatch
    /// until system commands become dialect-mapped.
    ///
    /// `None` on a Pad-only console — callers must degrade gracefully rather
    /// than assume a GP link exists.
    pub fn gp_sender(&self) -> Option<&OscSender> {
        self.gp.as_ref()
    }

    /// Whether the S-series GP OSC dialect is usable on this connection.
    pub fn has_gp(&self) -> bool {
        self.gp.is_some() && self.profile.has_surface(ConsoleSurface::SSeriesGp)
    }

    pub fn pad_sender(&self) -> Option<&IpadSender> {
        self.pad.as_ref()
    }

    /// Send a parameter to the console: GP OSC first, iPad protocol as the
    /// fallback for parameters GP OSC can't encode. No logging — callers
    /// either match on the outcome or use [`Self::send_parameter_logged`].
    pub async fn send_parameter(
        &self,
        addr: &ParameterAddress,
        value: &ParameterValue,
    ) -> SendOutcome {
        let outcome = self.send_parameter_inner(addr, value).await;
        if outcome.is_sent() {
            if let Some(log) = &self.sent_log {
                log.note_sent(addr, value);
            }
        }
        outcome
    }

    /// Route one write to the right surface.
    ///
    /// On an S-series console GP OSC is tried first and the Pad link picks up
    /// what GP cannot express (analog gain, phantom, GEQ, …) — the long-
    /// standing behaviour.
    ///
    /// On a Pad-only console (SD/Quantum) the GP branch is skipped entirely.
    /// It has to be: those consoles have no `/channel/{n}/…` dialect, yet
    /// nearly every ordinary parameter *encodes* as GP perfectly well, so
    /// trying GP first would serialize a fader move into a message the desk
    /// has never heard of and report it as sent. Routing on the profile — not
    /// on "can GP encode this?" — is what keeps that from happening.
    async fn send_parameter_inner(
        &self,
        addr: &ParameterAddress,
        value: &ParameterValue,
    ) -> SendOutcome {
        if !value.is_finite() {
            return SendOutcome::NonFinite;
        }
        if self.has_gp()
            && let Some(gp) = &self.gp
            && let Some((path, args)) =
                encode::encode_parameter_with_config(addr, value, gp.bus_layout().get().as_deref())
        {
            if gp.is_offline() {
                return SendOutcome::Offline;
            }
            return match gp.send(&path, args).await {
                Ok(()) => SendOutcome::SentGp,
                Err(e) => {
                    debug!(%addr, "GP OSC socket send failed: {e}");
                    SendOutcome::GpSendFailed
                }
            };
        }

        let Some(pad) = &self.pad else {
            return SendOutcome::NoPadSender;
        };
        let wire = PadWire::new(self.profile.primary_surface(), self.profile.pad_quirks);
        match ipad_encode::encode_pad_parameter(addr, value, &wire) {
            Some(_) if pad.is_offline() => SendOutcome::Offline,
            Some((path, args)) => match pad.send(&path, args).await {
                Ok(()) => SendOutcome::SentPad,
                Err(e) => {
                    debug!(%addr, "Pad socket send failed: {e}");
                    SendOutcome::PadSendFailed
                }
            },
            None => SendOutcome::NoEncoding,
        }
    }

    /// [`Self::send_parameter`] plus the standard log lines, prefixed with
    /// `ctx` (the engine name). Returns true if the message was handed to a
    /// sender successfully.
    pub async fn send_parameter_logged(
        &self,
        ctx: &'static str,
        addr: &ParameterAddress,
        value: &ParameterValue,
    ) -> bool {
        let outcome = self.send_parameter(addr, value).await;
        match outcome {
            SendOutcome::SentGp | SendOutcome::SentPad => {}
            SendOutcome::GpSendFailed => warn!(%addr, "{ctx}: GP OSC send failed"),
            SendOutcome::PadSendFailed => warn!(%addr, "{ctx}: iPad send failed"),
            SendOutcome::NoEncoding => {
                warn!(%addr, "{ctx}: cannot encode parameter for either protocol")
            }
            SendOutcome::NoPadSender => {
                debug!(%addr, "{ctx}: iPad-only parameter, no iPad sender wired")
            }
            SendOutcome::Offline => debug!(%addr, "{ctx}: not sent (offline mode)"),
            SendOutcome::NonFinite => warn!(%addr, %value, "{ctx}: refused a non-finite value"),
        }
        outcome.is_sent()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::ParameterPath;
    use crate::osc::ipad_client::IpadClient;

    async fn gp_sender() -> OscSender {
        let client = crate::osc::client::OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (sender, _rx) = client.into_parts();
        sender
    }

    async fn pad_sender() -> IpadSender {
        let client = IpadClient::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (sender, _rx) = client.into_parts();
        sender
    }

    fn gp_addr() -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::Fader,
        }
    }

    fn pad_only_addr() -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(1),
            parameter: ParameterPath::AnalogGain,
        }
    }

    #[tokio::test]
    async fn gp_covered_param_sends_via_gp() {
        let tx = ConsoleTx::new(gp_sender().await);
        let outcome = tx
            .send_parameter(&gp_addr(), &ParameterValue::Float(-10.0))
            .await;
        assert_eq!(outcome, SendOutcome::SentGp);
    }

    /// A fade step's echo may arrive after the next value has been sent.
    #[test]
    fn the_echo_of_an_earlier_value_is_still_an_echo() {
        let log = SentLog::new();
        for v in [-20.0, -12.0] {
            log.note_sent(&gp_addr(), &ParameterValue::Float(v));
        }
        for (v, echo) in [(-20.0, true), (-12.0, true), (-16.0, false)] {
            assert_eq!(log.is_echo(&gp_addr(), &ParameterValue::Float(v)), echo);
        }
        // Both have been heard: -20 again is the operator going back to it.
        assert!(!log.is_echo(&gp_addr(), &ParameterValue::Float(-20.0)));
    }

    /// Engines mirror what was sent, so a send Offline mode dropped must not
    /// count as one.
    #[tokio::test]
    async fn nothing_counts_as_sent_in_offline_mode() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = Arc::new(AtomicBool::new(true));
        let (mut gp, mut pad) = (gp_sender().await, pad_sender().await);
        gp.set_offline_flag(flag.clone());
        pad.set_offline_flag(flag.clone());
        let tx = ConsoleTx::with_pad(gp, Some(pad));
        for addr in [gp_addr(), pad_only_addr()] {
            let send = || tx.send_parameter(&addr, &ParameterValue::Float(1.0));
            flag.store(true, Ordering::Relaxed);
            assert_eq!(send().await, SendOutcome::Offline);
            flag.store(false, Ordering::Relaxed);
            assert!(send().await.is_sent());
        }
    }

    /// Whatever still holds a sender after Disconnect sends nothing more.
    #[tokio::test]
    async fn nothing_is_sent_once_disconnected() {
        let connection = tokio_util::sync::CancellationToken::new();
        let any = "127.0.0.1:0".parse().unwrap();
        let desk = "127.0.0.1:1".parse().unwrap();
        let gp = crate::osc::client::OscClient::new(any, desk, None)
            .await
            .unwrap();
        let (gp, _gp_rx) = gp.into_parts_with_log(None, connection.clone());
        let pad = IpadClient::new(any, desk, None).await.unwrap();
        let (pad, _pad_rx) = pad.into_parts_with_cancel(connection.clone());
        let tx = ConsoleTx::with_pad(gp, Some(pad));
        for addr in [gp_addr(), pad_only_addr()] {
            let sent = tx.send_parameter(&addr, &ParameterValue::Float(1.0)).await;
            assert!(sent.is_sent());
        }
        connection.cancel();
        for addr in [gp_addr(), pad_only_addr()] {
            let sent = tx.send_parameter(&addr, &ParameterValue::Float(1.0)).await;
            assert!(!sent.is_sent(), "{addr}");
        }
    }

    #[tokio::test]
    async fn pad_only_param_without_pad_sender_reports_no_pad() {
        let tx = ConsoleTx::new(gp_sender().await);
        let outcome = tx
            .send_parameter(&pad_only_addr(), &ParameterValue::Float(0.0))
            .await;
        assert_eq!(outcome, SendOutcome::NoPadSender);
        assert!(!outcome.is_sent());
    }

    #[tokio::test]
    async fn pad_only_param_with_pad_sender_sends_via_pad() {
        let tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        let outcome = tx
            .send_parameter(&pad_only_addr(), &ParameterValue::Float(0.0))
            .await;
        assert_eq!(outcome, SendOutcome::SentPad);
    }

    /// On a 10-aux / 14-group desk, Group 1 is bus 80. Sends used to assume
    /// 8 auxes and put it on 78, which is Aux 9 (audit H1).
    #[tokio::test]
    async fn gp_writes_follow_the_published_bus_layout() {
        let desk = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = crate::osc::client::OscClient::new(
            "127.0.0.1:0".parse().unwrap(),
            desk.local_addr().unwrap(),
            None,
        )
        .await
        .unwrap();
        let (sender, _rx) = client.into_parts();
        // An engine's clone, taken before the layout is known, still sees it.
        let tx = ConsoleTx::new(sender.clone());
        let ten_aux: Vec<bool> = (0..24).map(|i| i < 10).collect();
        assert!(sender.bus_layout().set(&ten_aux));

        let group1 = ParameterAddress {
            channel: ChannelId::Group(1),
            parameter: ParameterPath::Fader,
        };
        assert!(
            tx.send_parameter(&group1, &ParameterValue::Float(-5.0))
                .await
                .is_sent()
        );

        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), desk.recv_from(&mut buf))
            .await
            .expect("the desk should receive the write")
            .unwrap();
        let (_, packet) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
        let rosc::OscPacket::Message(msg) = packet else {
            panic!("expected a message");
        };
        assert_eq!(msg.addr, "/channel/80/fader");
    }

    #[tokio::test]
    async fn non_finite_values_are_never_sent() {
        let tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for addr in [gp_addr(), pad_only_addr()] {
                let outcome = tx.send_parameter(&addr, &ParameterValue::Float(bad)).await;
                assert_eq!(outcome, SendOutcome::NonFinite, "{bad} to {addr}");
            }
        }
    }

    // ── SentLog ─────────────────────────────────────────────────────────

    fn fader(ch: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(ch),
            parameter: ParameterPath::Fader,
        }
    }

    #[test]
    fn sent_log_matches_an_echo_within_float_tolerance() {
        let log = SentLog::new();
        log.note_sent(&fader(1), &ParameterValue::Float(-10.0));
        // The desk re-quantizes floats slightly; that is still our echo.
        assert!(log.is_echo(&fader(1), &ParameterValue::Float(-10.005)));
        // A move beyond the tolerance is an operator move, not an echo.
        assert!(!log.is_echo(&fader(1), &ParameterValue::Float(-10.5)));
        // A different address is never our echo.
        assert!(!log.is_echo(&fader(2), &ParameterValue::Float(-10.0)));
    }

    #[test]
    fn sent_log_entries_expire_after_the_window() {
        let log = SentLog::new();
        log.note_sent(&fader(1), &ParameterValue::Float(-10.0));
        assert!(log.is_echo(&fader(1), &ParameterValue::Float(-10.0)));
        std::thread::sleep(SENT_LOG_WINDOW + Duration::from_millis(60));
        // Past the window the same value is an operator move again.
        assert!(!log.is_echo(&fader(1), &ParameterValue::Float(-10.0)));
    }

    #[test]
    fn sent_log_sweep_is_rate_limited_not_per_send() {
        // A full-scope recall bursts thousands of sends inside one window.
        // None of them may trigger a sweep after the first, and every one
        // must still be recognized as our echo.
        let log = SentLog::new();
        for ch in 1..=2000u16 {
            log.note_sent(&fader(ch), &ParameterValue::Float(-10.0));
        }
        assert_eq!(
            log.len(),
            2000,
            "nothing sent inside the window may be swept"
        );
        assert!(log.is_echo(&fader(1), &ParameterValue::Float(-10.0)));
        assert!(log.is_echo(&fader(2000), &ParameterValue::Float(-10.0)));
    }

    #[tokio::test]
    async fn default_profile_encodes_with_s21_quirks() {
        let tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        assert_eq!(
            tx.profile().pad_quirks,
            crate::model::family::PadQuirks::S21
        );
    }

    #[tokio::test]
    async fn profile_quirks_change_the_encoded_path() {
        use crate::model::family::{ConsoleProfile, PadQuirks};

        let addr = ParameterAddress {
            channel: ChannelId::ControlGroup(1),
            parameter: ParameterPath::CgLevel,
        };
        let wire_for =
            |tx: &ConsoleTx| PadWire::new(tx.profile().primary_surface(), tx.profile().pad_quirks);

        // CG 1 encodes as wire 0 under the S21 quirks…
        let s21 = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        let (path, _) = crate::osc::ipad_encode::encode_pad_parameter(
            &addr,
            &ParameterValue::Int(0),
            &wire_for(&s21),
        )
        .unwrap();
        assert_eq!(path, "/Control_Groups/0/CGs_level");

        // …and as wire 1 once the handle carries a profile without that quirk.
        let mut tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        let mut profile = ConsoleProfile::default();
        profile.pad_quirks = PadQuirks {
            control_groups_zero_based: false,
            ..PadQuirks::S21
        };
        tx.set_profile(Arc::new(profile));
        let (path, _) = crate::osc::ipad_encode::encode_pad_parameter(
            &addr,
            &ParameterValue::Int(0),
            &wire_for(&tx),
        )
        .unwrap();
        assert_eq!(path, "/Control_Groups/1/CGs_level");
    }

    /// The blocker this phase exists to fix: on a Pad-only console every
    /// ordinary parameter still *encodes* as GP OSC, so a GP-first router
    /// would fire a fader move at a dialect the desk has never heard of and
    /// report success.
    #[tokio::test]
    async fn pad_only_console_never_routes_a_gp_encodable_parameter_to_gp() {
        use crate::model::family::{ConsoleFamily, ConsoleProfile};

        // A plain input fader — GP OSC encodes this perfectly well.
        let addr = gp_addr();
        assert!(
            crate::osc::encode::encode_parameter(&addr, &ParameterValue::Float(-10.0)).is_some(),
            "test premise: the fader must be GP-encodable"
        );

        let profile = Arc::new(ConsoleProfile::for_family(ConsoleFamily::Quantum));
        let tx = ConsoleTx::pad_only(pad_sender().await, profile);
        assert!(!tx.has_gp(), "a Quantum has no GP OSC dialect");
        assert!(tx.gp_sender().is_none());

        let outcome = tx
            .send_parameter(&addr, &ParameterValue::Float(-10.0))
            .await;
        assert_eq!(
            outcome,
            SendOutcome::SentPad,
            "a Pad-only console must receive this over the Pad surface, not GP"
        );
    }

    #[tokio::test]
    async fn s_series_still_prefers_gp_for_gp_encodable_parameters() {
        // The other half of the contract: nothing changes for the S21.
        let tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        assert!(tx.has_gp());
        let outcome = tx
            .send_parameter(&gp_addr(), &ParameterValue::Float(-10.0))
            .await;
        assert_eq!(outcome, SendOutcome::SentGp);
    }

    #[tokio::test]
    async fn unwiring_pad_sender_restores_no_pad() {
        let mut tx = ConsoleTx::with_pad(gp_sender().await, Some(pad_sender().await));
        tx.set_pad_sender(None);
        assert!(!tx.has_pad());
        let outcome = tx
            .send_parameter(&pad_only_addr(), &ParameterValue::Float(0.0))
            .await;
        assert_eq!(outcome, SendOutcome::NoPadSender);
    }
}
