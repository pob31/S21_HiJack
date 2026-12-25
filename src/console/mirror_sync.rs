//! Which mirrored values can't be trusted yet.
//!
//! The app fills its mirror by asking the desk for every value: when it
//! connects, when the desk comes back after a silence, and when Offline mode
//! ends. Those answers are the desk stating where it is, not the operator
//! moving something. They used to run the whole operator chain, so connecting
//! made gangs and pan link write to the desk (audit 2026-12-25,
//! ganging-macros-1).
//!
//! [`MirrorSync`] is shared by every link of one connection and consulted by
//! the inbound chain (`console::inbound`). A GP OSC dump arrives as one flood
//! that can't be told from operator moves, so it leaves the whole mirror
//! unsettled for as long as it runs. Values asked for one at a time (the Pad
//! sweep, what a dump left out) are marked one by one instead: a sweep of a
//! large desk takes minutes, too long to hold every gang.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::console::automation_registry::AutomationRegistry;
use crate::model::parameter::{ParameterAddress, ParameterValue};

/// Shared by the links and the inbound chain of one connection.
#[derive(Clone, Default)]
pub struct MirrorSync(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// No mirrored value counts: a full dump is on its way, or the desk could
    /// not be heard (Offline mode, no answer) and one has to follow.
    unsettled: AtomicBool,
    /// The desk went silent and has not been read since.
    out_of_touch: AtomicBool,
    values: Mutex<Values>,
}

#[derive(Default)]
struct Values {
    /// Asked for, answer expected; until the given time if the app has given
    /// up on it, as the answer may only be late.
    awaited: HashMap<ParameterAddress, Option<Instant>>,
    /// The mirrored value may be old and nobody is asking for the current one.
    doubtful: HashSet<ParameterAddress>,
    /// What has arrived since the mirror became unsettled. A dump brings each
    /// value once; when one changes again, a hand is on it.
    arrived: HashSet<ParameterAddress>,
    /// When the real iPad last asked the desk for a value (Mode 3).
    ipad_asked: Option<Instant>,
}

/// How long an answer may be late.
const LATE_ANSWER: Duration = Duration::from_secs(5);
/// How long after the iPad's last query the desk's messages may be answers.
const IPAD_ANSWERS: Duration = Duration::from_secs(5);

/// What a value that just arrived says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// Where the control is: the answer to a request.
    Answer,
    /// A move, but the value held before it was not to be trusted, so how far
    /// it went is unknown.
    MoveFromUnknown,
    Move,
}

impl MirrorSync {
    fn values(&self) -> std::sync::MutexGuard<'_, Values> {
        self.0.values.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Distrust, or trust again, the mirror as a whole.
    pub fn set_unsettled(&self, unsettled: bool) {
        self.values().arrived.clear();
        self.0.unsettled.store(unsettled, Ordering::Release);
    }

    /// The desk has gone silent, or is being read again. Not for one that is
    /// known to leave queries unanswered: its silence says nothing.
    pub fn set_out_of_touch(&self, out_of_touch: bool) {
        self.0.out_of_touch.store(out_of_touch, Ordering::Release);
    }

    pub fn is_out_of_touch(&self) -> bool {
        self.0.out_of_touch.load(Ordering::Acquire)
    }

    pub fn is_unsettled(&self) -> bool {
        self.0.unsettled.load(Ordering::Acquire)
    }

    /// These values are being asked for one at a time, in place of any earlier
    /// request.
    pub fn await_values(&self, addresses: impl IntoIterator<Item = ParameterAddress>) {
        let mut v = self.values();
        v.awaited = addresses.into_iter().map(|a| (a, None)).collect();
    }

    /// This one value is being asked for now.
    pub fn await_value(&self, address: &ParameterAddress) {
        self.values().awaited.insert(address.clone(), None);
    }

    /// The desk didn't answer for this value; stop waiting for it.
    pub fn give_up(&self, address: &ParameterAddress) {
        let mut v = self.values();
        if let Some(until) = v.awaited.get_mut(address) {
            *until = Some(Instant::now() + LATE_ANSWER);
            v.doubtful.insert(address.clone());
        }
    }

    /// Stop waiting for every value still unanswered.
    pub fn give_up_all(&self) {
        let mut v = self.values();
        let awaited = std::mem::take(&mut v.awaited);
        v.doubtful.extend(awaited.into_keys());
    }

    /// These may have changed unseen, and nothing will ask for them.
    pub fn doubt(&self, addresses: impl IntoIterator<Item = ParameterAddress>) {
        self.values().doubtful.extend(addresses);
    }

    /// The app has just sent this value, so what the mirror holds is right.
    pub fn settle(&self, address: &ParameterAddress) {
        self.values().doubtful.remove(address);
    }

    /// The real iPad asked the desk for a value (Mode 3).
    pub fn ipad_asked(&self) {
        self.values().ipad_asked = Some(Instant::now());
    }

    /// The desk sent this to the real iPad. Soon after the iPad asked for
    /// values, and without a trusted one to compare with, take it as the
    /// answer it most likely is.
    pub fn overheard(&self, address: &ParameterAddress, mirrored: bool) {
        let mut v = self.values();
        if v.ipad_asked.is_some_and(|at| at.elapsed() < IPAD_ANSWERS)
            && (!mirrored || v.doubtful.contains(address))
        {
            v.awaited.insert(address.clone(), None);
        }
    }

    /// A value arrived for `address`.
    pub fn arrived(&self, address: &ParameterAddress) -> Arrival {
        let mut v = self.values();
        let awaited = v
            .awaited
            .remove(address)
            .is_some_and(|until| until.is_none_or(|t| Instant::now() < t));
        let doubtful = v.doubtful.remove(address);
        if self.is_unsettled() {
            if v.arrived.insert(address.clone()) {
                Arrival::Answer
            } else {
                Arrival::MoveFromUnknown
            }
        } else if awaited {
            Arrival::Answer
        } else if doubtful {
            Arrival::MoveFromUnknown
        } else {
            Arrival::Move
        }
    }

    /// Whether the mirrored value can be built on, as a relative gang does
    /// when it adds a move to a sibling's level.
    pub fn is_trusted(&self, address: &ParameterAddress) -> bool {
        if self.is_unsettled() {
            return false;
        }
        let v = self.values();
        !v.awaited.contains_key(address) && !v.doubtful.contains(address)
    }
}

/// What a gang or pan link has to heed about the controls it is about to set.
#[derive(Clone, Copy)]
pub struct Held<'a> {
    /// Whether their mirrored values can be built on.
    pub sync: &'a MirrorSync,
    /// Fades that may be moving them. The operator's move takes a control
    /// over from its fade, and the controls that follow it with it: a fade
    /// left running put them back within 50 ms.
    pub automation: Option<&'a AutomationRegistry>,
    /// Collects the controls that were changed, for the dirty tracker.
    pub changed: Option<&'a Mutex<Vec<ParameterAddress>>>,
}

impl Held<'_> {
    /// `address` is about to be set on the operator's behalf.
    pub fn release(&self, address: &ParameterAddress) {
        if let Some(automation) = self.automation {
            automation.release(address);
        }
    }

    /// `address` was set to `new`. The change is the operator's as much as the
    /// move it follows, and has to be saved with it.
    pub fn note_set(
        &self,
        address: &ParameterAddress,
        old: Option<&ParameterValue>,
        new: &ParameterValue,
    ) {
        if let Some(changed) = self.changed
            && old.is_some_and(|old| {
                crate::console::inbound::is_meaningful_change(&address.parameter, old, new)
            })
        {
            changed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(address.clone());
        }
    }
}

/// Notices the end of Offline mode. The toggle only flips a shared flag, so
/// each link watches it on every message and every tick.
#[derive(Default)]
pub struct OfflineWatch {
    was_offline: bool,
}

impl OfflineWatch {
    /// Note the flag's present value; true once when Offline mode has ended.
    pub fn back_online(&mut self, offline: &AtomicBool) -> bool {
        let now = offline.load(Ordering::Relaxed);
        std::mem::replace(&mut self.was_offline, now) && !now
    }
}

/// How long the desk may take to start a dump after `/console/resend`.
const DUMP_START_LIMIT: Duration = Duration::from_secs(12);
/// From this many different values on, what arrives is the dump. Fewer is the
/// operator moving a control on a desk that has not started it.
const DUMP_FLOOD: usize = 50;
/// The dump has landed once no new address has come for this long.
const DUMP_QUIET: Duration = Duration::from_millis(1_500);

#[derive(Debug, PartialEq, Eq)]
pub enum DumpPhase {
    Running,
    Landed,
    /// The desk never started.
    NoShow,
}

/// Follows one dump to its end.
///
/// The end is when *new* addresses stop coming. Waiting for silence instead
/// would never end while the operator rides a fader, which repeats one
/// address, and the gangs would stay held.
pub struct DumpProgress {
    began: Instant,
    last_new: Instant,
    arrived: HashSet<ParameterAddress>,
}

impl DumpProgress {
    pub fn new(now: Instant) -> Self {
        Self {
            began: now,
            last_new: now,
            arrived: HashSet::new(),
        }
    }

    pub fn note(&mut self, address: &ParameterAddress, now: Instant) {
        if !self.arrived.contains(address) {
            self.arrived.insert(address.clone());
            self.last_new = now;
        }
    }

    pub fn phase(&self, now: Instant) -> DumpPhase {
        if self.arrived.len() < DUMP_FLOOD {
            if now.saturating_duration_since(self.began) >= DUMP_START_LIMIT {
                DumpPhase::NoShow
            } else {
                DumpPhase::Running
            }
        } else if now.saturating_duration_since(self.last_new) >= DUMP_QUIET {
            DumpPhase::Landed
        } else {
            DumpPhase::Running
        }
    }

    /// Whether this dump brought a value for `address`.
    pub fn brought(&self, address: &ParameterAddress) -> bool {
        self.arrived.contains(address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::channel::ChannelId;
    use crate::model::parameter::ParameterPath;

    fn fader(n: u16) -> ParameterAddress {
        ParameterAddress {
            channel: ChannelId::Input(n),
            parameter: ParameterPath::Fader,
        }
    }

    #[test]
    fn an_awaited_value_is_an_answer_once() {
        let sync = MirrorSync::default();
        sync.await_values([fader(1), fader(2)]);
        assert!(!sync.is_trusted(&fader(2)));
        assert_eq!(sync.arrived(&fader(1)), Arrival::Answer);
        assert!(sync.is_trusted(&fader(1)));
        assert_eq!(sync.arrived(&fader(1)), Arrival::Move);

        // Unanswered for now: the answer may be late.
        sync.give_up(&fader(2));
        assert!(!sync.is_trusted(&fader(2)));
        assert_eq!(sync.arrived(&fader(2)), Arrival::Answer);
        // Unanswered for good: the next one is a move from who knows where.
        sync.await_values([fader(2)]);
        sync.give_up_all();
        assert!(!sync.is_trusted(&fader(2)));
        assert_eq!(sync.arrived(&fader(2)), Arrival::MoveFromUnknown);
        assert_eq!(sync.arrived(&fader(2)), Arrival::Move);

        // What the app sends is known.
        sync.doubt([fader(3)]);
        sync.settle(&fader(3));
        assert!(sync.is_trusted(&fader(3)));
    }

    #[test]
    fn each_value_is_an_answer_once_while_unsettled() {
        let sync = MirrorSync::default();
        sync.set_unsettled(true);
        assert_eq!(sync.arrived(&fader(1)), Arrival::Answer);
        assert_eq!(sync.arrived(&fader(1)), Arrival::MoveFromUnknown);
        // The dump starts.
        sync.set_unsettled(true);
        assert_eq!(sync.arrived(&fader(1)), Arrival::Answer);
        assert!(!sync.is_trusted(&fader(9)));
        sync.set_unsettled(false);
        assert_eq!(sync.arrived(&fader(1)), Arrival::Move);
    }

    #[test]
    fn an_overheard_value_is_an_answer_unless_it_was_known() {
        let sync = MirrorSync::default();
        sync.overheard(&fader(1), false);
        assert_eq!(
            sync.arrived(&fader(1)),
            Arrival::Move,
            "the iPad asked nothing"
        );
        sync.ipad_asked();
        sync.overheard(&fader(1), false);
        assert_eq!(sync.arrived(&fader(1)), Arrival::Answer);
        sync.overheard(&fader(1), true);
        assert_eq!(sync.arrived(&fader(1)), Arrival::Move);
    }

    #[test]
    fn a_dump_ends_although_a_fader_is_being_ridden() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut dump = DumpProgress::new(t0);
        for n in 1..=60 {
            dump.note(&fader(n), ms(3_000));
        }
        for i in 0..200 {
            dump.note(&fader(1), ms(3_000 + i * 10));
        }
        assert_eq!(dump.phase(ms(4_000)), DumpPhase::Running);
        assert_eq!(dump.phase(ms(5_000)), DumpPhase::Landed);
        assert!(dump.brought(&fader(60)) && !dump.brought(&fader(61)));
    }

    #[test]
    fn a_few_moves_are_not_a_dump() {
        let t0 = Instant::now();
        let mut dump = DumpProgress::new(t0);
        dump.note(&fader(1), t0);
        let after = |s| t0 + Duration::from_secs(s);
        assert_eq!(dump.phase(after(11)), DumpPhase::Running);
        assert_eq!(dump.phase(after(12)), DumpPhase::NoShow);
    }

    #[test]
    fn the_end_of_offline_mode_is_reported_once() {
        let flag = AtomicBool::new(false);
        let mut watch = OfflineWatch::default();
        assert!(!watch.back_online(&flag));
        flag.store(true, Ordering::Relaxed);
        assert!(!watch.back_online(&flag));
        flag.store(false, Ordering::Relaxed);
        assert!(watch.back_online(&flag));
        assert!(!watch.back_online(&flag));
    }
}
