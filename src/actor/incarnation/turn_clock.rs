//! Per-actor turn clock backing the stuck-turn watchdog.
//!
//! Each spawned actor gets one [`TurnClock`], created once at spawn time and
//! held by exactly two parties: the actor's own run loop, which writes it
//! (marking a `handle` invocation's start and end), and the system registry
//! entry for that actor, which reads it (answering
//! [`ActorSystem::turn_elapsed`](crate::system::ActorSystem::turn_elapsed) and
//! [`ActorSystem::stuck_actors`](crate::system::ActorSystem::stuck_actors)).
//! It is never reachable from an [`ActorHandle`](crate::actor::handle::ActorHandle),
//! so cloning a handle never touches it.
//!
//! The clock is gated by its owning system's mode word: the watchdog bit is
//! set while a turn warning threshold is in effect (see
//! [`ActorSystem::set_turn_warning_threshold`](crate::system::ActorSystem::set_turn_warning_threshold)).
//! While it is off, starting a turn costs one relaxed load and a branch, with
//! no clock read and no store, so an actor whose system never enables the
//! watchdog pays nothing beyond that check. The clock is purely
//! observational either way: nothing here ever reads back into the run loop,
//! raises a stop, or changes how a callback completes.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::actor::incarnation::IncarnationRef;
use crate::actor::panic::PanicPayload;
use crate::telemetry::{
    push_about, EventKind, HookKind, Mode, TelemetryEvent, TurnOutcome, CTL_DEADLOCK,
    CTL_TRACK_TURNS, CTL_WATCHDOG,
};

/// Process-wide reference point every [`TurnClock`] timestamp is measured
/// from. A plain `std::time::Instant`, not tokio's, so a paused test clock
/// can never freeze it: the watchdog's notion of elapsed time always tracks
/// the real wall clock, even under a paused tokio time source.
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

#[cfg(test)]
thread_local! {
    /// The clock reads this thread has made through [`now_nanos`].
    static CLOCK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// What this thread runs once between the two reads of a look, for the
    /// test of a turn that ends and another that begins there.
    static MID_VIEW: std::cell::Cell<Option<fn(&TurnClock)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// What this thread runs between the two stores of a counted turn's end,
    /// for the test of what a look finds there.
    static MID_END: std::cell::Cell<Option<fn(&TurnClock)>> =
        const { std::cell::Cell::new(None) };
}

/// How many times this thread has read the clock through [`now_nanos`], for
/// tests that assert a path reads none.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn clock_reads_this_thread() -> u64 {
    CLOCK_READS.with(std::cell::Cell::get)
}

/// Nanoseconds elapsed since the process-wide epoch, saturating rather than
/// overflowing at the extremes.
pub(crate) fn now_nanos() -> u64 {
    #[cfg(test)]
    CLOCK_READS.with(|reads| reads.set(reads.get() + 1));
    let elapsed = Instant::now().saturating_duration_since(epoch());
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// How many kinds of one incarnation a reader tells apart.
const KINDS_CAP: usize = 64;
/// The kinds one chunk of the table holds.
const KINDS_CHUNK: usize = 8;
/// The bit of the kind word that every timed begin flips: a look that reads
/// the word twice tells a turn from the one before it even when the clock
/// gave both the same start.
const KIND_PHASE: u32 = 1 << 31;
/// The index a turn stores for a kind past the cap.
const INDEX_OTHER: u32 = KIND_PHASE - 1;
/// The word a reader gets for a kind past the cap.
#[cfg(feature = "telemetry")]
const KIND_OTHER: &str = "other";

/// The message kinds one incarnation has named, in the order it first named
/// them. Only the actor's task adds a kind; a slot is written once, so a
/// reader on another task walks the table without a lock.
#[derive(Debug, Default)]
struct Kinds {
    slots: [OnceLock<&'static str>; KINDS_CHUNK],
    more: OnceLock<Box<Kinds>>,
}

impl Kinds {
    /// The place of `kind` in the table, added when it is new; `None` past
    /// the cap. Called by the actor's own task only.
    fn place_of(&self, kind: &'static str) -> Option<u32> {
        let mut chunk = self;
        let mut base = 0;
        loop {
            for (at, slot) in chunk.slots.iter().enumerate() {
                let known = slot.get_or_init(|| kind);
                if known.len() == kind.len()
                    && (std::ptr::eq(known.as_ptr(), kind.as_ptr()) || *known == kind)
                {
                    return u32::try_from(base + at).ok();
                }
            }
            base += KINDS_CHUNK;
            if base >= KINDS_CAP {
                return None;
            }
            chunk = chunk.more.get_or_init(Box::default);
        }
    }

    /// The kind at `place`, when the table holds one there.
    #[cfg(feature = "telemetry")]
    fn at(&self, place: u32) -> Option<&'static str> {
        let mut place = usize::try_from(place).ok()?;
        let mut chunk = self;
        while place >= KINDS_CHUNK {
            chunk = chunk.more.get()?;
            place -= KINDS_CHUNK;
        }
        chunk.slots[place].get().copied()
    }
}

/// What one look reads of an actor's clock: every value belongs to the same
/// moment between two of the actor's turn boundaries.
#[cfg(feature = "telemetry")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TurnView {
    /// The raw token of the turn in flight; `0` when none is.
    pub(crate) token: u64,
    /// How long the turn in flight has run.
    pub(crate) in_turn: Option<Duration>,
    /// The message kind of the turn in flight, when it is a `handle` turn of
    /// an actor that names kinds.
    pub(crate) message: Option<&'static str>,
    /// The turns begun while turns were counted, the one in flight included.
    pub(crate) turns: u64,
    /// The summed length of the counted turns that have ended.
    pub(crate) busy: Duration,
}

/// The cells of one actor's clock: the identity the wait graph names the
/// actor by, the start of the turn in flight, the turns begun and their
/// summed length, the message kind of the turn in flight and the size the
/// actor reported for itself.
#[derive(Debug, Default)]
struct TurnCell {
    /// The actor's incarnation number, fixed at the spawn (see
    /// [`TurnClock::id`]); `0` for a clock no spawn made.
    id: u64,
    /// `0` means no turn is in flight; any other value is one plus the
    /// nanosecond offset, from the process-wide epoch, at which the current
    /// turn began.
    started: AtomicU64,
    /// The turns begun while turns are counted.
    turns: AtomicU64,
    /// The summed length, in nanoseconds, of the counted turns that have
    /// ended. Written after the turn's start is cleared, so no reader holds
    /// one turn both in flight and in this sum.
    busy: AtomicU64,
    /// The kind word. Below [`KIND_PHASE`]: one plus the place, in `kinds`,
    /// of the message kind of the turn in flight, `0` when that turn names
    /// none. Every begin that stores a start stores `0` there first and flips
    /// the phase bit.
    message: AtomicU32,
    /// The kinds this incarnation has named, made at its first timed turn
    /// that names one.
    kinds: OnceLock<Box<Kinds>>,
    /// One plus the size, in bytes, the actor reported for itself; `0` until
    /// it reports.
    reported: AtomicU64,
}

/// The control bits that make a turn write its start into the cell.
const STORES: u64 = CTL_WATCHDOG | CTL_TRACK_TURNS;

/// The flags of a [`TurnMode`], in its top four bits.
const FLAG_STORED: u64 = 1 << 63;
const FLAG_TRACKS: u64 = 1 << 62;
const FLAG_DEADLOCK: u64 = 1 << 61;
const FLAG_FINISHED: u64 = 1 << 60;
/// The clock offset of a [`TurnMode`], in its low sixty bits.
const OFFSET: u64 = (1 << 60) - 1;

/// What a turn's start read from the mode word, handed back to its end: the
/// flags the turn needs and the clock offset it read, in one word so a hook
/// that keeps it across a wait grows by eight bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TurnMode(u64);

#[allow(dead_code)]
impl TurnMode {
    /// Whether the turn's start found nothing that asks for the clock, the
    /// caller token or the turn's event: no flag is set and no clock offset
    /// was read, so the turn's end has nothing to undo or report.
    #[inline(always)]
    pub(crate) fn is_idle(self) -> bool {
        self.0 == 0
    }

    /// Whether the turn stored its start, so readers on other tasks see it
    /// in flight.
    #[inline(always)]
    pub(crate) fn stored(self) -> bool {
        self.0 & FLAG_STORED != 0
    }

    /// Whether turns are counted and flagged in flight.
    pub(crate) fn tracks(self) -> bool {
        self.0 & FLAG_TRACKS != 0
    }

    /// Whether sends that wait are recorded in the wait graph.
    pub(crate) fn deadlock(self) -> bool {
        self.0 & FLAG_DEADLOCK != 0
    }

    /// Whether some sink took events of `kind` when the turn began. A turn
    /// holds the answer for `TurnFinished` only, the one kind it raises; any
    /// other kind reads as not armed.
    pub(crate) fn armed(self, kind: EventKind) -> bool {
        matches!(kind, EventKind::TurnFinished) && self.0 & FLAG_FINISHED != 0
    }

    /// One plus the clock offset `begin` read, or `0` when it read none.
    fn t0(self) -> u64 {
        self.0 & OFFSET
    }
}

/// Per-actor record of the currently in-flight `handle` invocation, if any,
/// gated by the owning system's mode word.
///
/// Created once per spawned actor and given to exactly two owners: the run
/// loop's own copy (the writer, via [`begin`](Self::begin) and
/// [`end`](Self::end)) and the system registry entry's copy (the reader, via
/// [`token`](Self::token) and [`elapsed`](Self::elapsed)).
///
/// Holds two shared cells: the actor's own turn cell (`started` is `0` when
/// no turn is in flight, otherwise one plus the nanosecond offset, from the
/// process-wide epoch, at which the current turn began), and the owning
/// system's mode word, whose watchdog bit says whether turns are timed.
/// Cloning a `TurnClock` shares both, so the run loop's copy and the
/// registry's copy always agree on the current turn state and on whether the
/// watchdog is currently on.
///
/// Reading the mode word on every [`begin`](Self::begin) means a turn already
/// in flight when the watchdog is first switched on was never timed and
/// stays untimed for its own duration; the next turn is timed normally.
/// Switching the watchdog off mid-turn does not un-time that turn early -
/// [`elapsed`](Self::elapsed) still reports it until
/// [`end`](Self::end) clears it - but no further turn is timed until it is
/// switched on again.
#[derive(Debug, Clone)]
pub(crate) struct TurnClock {
    cell: Arc<TurnCell>,
    mode: Arc<Mode>,
}

impl Default for TurnClock {
    /// A clock on a disarmed mode: no turn is ever timed.
    fn default() -> Self {
        Self::new(Mode::new())
    }
}

impl TurnClock {
    /// Creates a clock on `mode`: typically the owning
    /// [`ActorSystem`](crate::system::ActorSystem)'s own mode, so a switch
    /// made there takes effect for this clock immediately, with no separate
    /// signaling.
    pub(crate) fn new(mode: Arc<Mode>) -> Self {
        Self::with_id(mode, 0)
    }

    /// A clock on `mode` whose id is `id`: the incarnation number of the actor
    /// it serves, which is also its wait token.
    pub(crate) fn with_id(mode: Arc<Mode>, id: u64) -> Self {
        Self {
            cell: Arc::new(TurnCell {
                id,
                ..TurnCell::default()
            }),
            mode,
        }
    }

    /// A clock whose watchdog is on, for tests that exercise actual timing.
    #[cfg(test)]
    pub(crate) fn timed() -> Self {
        let mode = Mode::new();
        mode.set_ctl(CTL_WATCHDOG, true);
        Self::new(mode)
    }

    /// The wait token of the incarnation this clock serves: its incarnation
    /// number, drawn once from the process-wide counter, so it is nonzero, the
    /// same for every clone and never given to another incarnation, in this
    /// system or any other; the wait graph never reads a successor as its
    /// predecessor. `0` for a clock no spawn made.
    pub(crate) fn id(&self) -> u64 {
        self.cell.id
    }

    /// Starts a turn. One relaxed load of the mode word decides everything:
    /// the clock is read only when the watchdog, turn tracking or a sink of
    /// `TurnFinished` asks for it, and the turn's start and the turn count are
    /// stored only under the watchdog or turn tracking. With none of them on,
    /// that load and a branch are the whole cost. Returns what the word said,
    /// for the turn's end; a caller may ignore it.
    #[inline]
    pub(crate) fn begin(&self) -> TurnMode {
        let word = self.mode.word();
        if word & (STORES | CTL_DEADLOCK | EventKind::TurnFinished.bit()) == 0 {
            return TurnMode(0);
        }
        self.begin_flagged(word)
    }

    /// The part of [`begin`](Self::begin) that runs only when something asks
    /// for the clock or the caller token.
    #[inline(never)]
    fn begin_flagged(&self, word: u64) -> TurnMode {
        let mut flags = 0;
        if word & STORES != 0 {
            flags |= FLAG_STORED;
        }
        if word & CTL_TRACK_TURNS != 0 {
            flags |= FLAG_TRACKS;
        }
        if word & CTL_DEADLOCK != 0 {
            flags |= FLAG_DEADLOCK;
        }
        let finished = word & EventKind::TurnFinished.bit() != 0;
        if finished {
            flags |= FLAG_FINISHED;
        }
        if word & STORES == 0 && !finished {
            return TurnMode(flags);
        }
        let t0 = now_nanos().saturating_add(1).min(OFFSET);
        if word & STORES != 0 {
            if word & CTL_TRACK_TURNS != 0 {
                // Single writer: the task that runs the turns.
                let begun = self.cell.turns.load(Ordering::Relaxed);
                self.cell
                    .turns
                    .store(begun.wrapping_add(1), Ordering::Release);
            }
            // No kind yet: a callback that is not `handle` names none, and
            // `handle` names its own after this. Every store of a begin is a
            // `Release`, after the `Release` that cleared the turn before: a
            // reader that sees any of them sees that clear too, so it never
            // joins this turn's count or cleared kind to the earlier start.
            // The start is stored last.
            let phase = !self.cell.message.load(Ordering::Relaxed) & KIND_PHASE;
            self.cell.message.store(phase, Ordering::Release);
            self.cell.started.store(t0, Ordering::Release);
        }
        TurnMode(flags | t0)
    }

    /// Names the message of the turn in flight for a reader on another task.
    /// Called by the actor's own task, inside a turn that stored its start
    /// ([`TurnMode::stored`]); a turn that is not timed never calls it.
    #[inline(never)]
    pub(crate) fn show_message(&self, kind: Option<&'static str>) {
        let index = match kind {
            None => 0,
            Some(kind) => {
                let kinds = self.cell.kinds.get_or_init(Box::default);
                kinds
                    .place_of(kind)
                    .map_or(INDEX_OTHER, |place| place.saturating_add(1))
            }
        };
        // The task's own word: the begin of this turn set its phase.
        let phase = self.cell.message.load(Ordering::Relaxed) & KIND_PHASE;
        self.cell.message.store(phase | index, Ordering::Release);
    }

    /// Records the size the actor reports for itself.
    pub(crate) fn report_memory(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.cell
            .reported
            .store(bytes.saturating_add(1), Ordering::Relaxed);
    }

    /// The size the actor last reported for itself, when it reported one.
    #[cfg(feature = "telemetry")]
    pub(crate) fn reported_memory(&self) -> Option<usize> {
        match self.cell.reported.load(Ordering::Relaxed) {
            0 => None,
            stored => Some(usize::try_from(stored - 1).unwrap_or(usize::MAX)),
        }
    }

    /// Ends the turn `mode` began: clears the start `begin` stored, if it
    /// stored one, and returns how long the turn took when `begin` read the
    /// clock and a sink took `TurnFinished` at that moment. One clock read
    /// at most.
    #[inline]
    pub(crate) fn end_timed(&self, mode: TurnMode) -> Option<Duration> {
        if mode.is_idle() {
            return None;
        }
        self.end_flagged(mode)
    }

    /// The part of [`end_timed`](Self::end_timed) that runs only for a turn
    /// whose start found something that asks for the clock. A counted turn
    /// adds its length to the busy time after its start is cleared, so a
    /// reader that still sees the turn in flight has not seen it in the sum.
    #[inline(never)]
    fn end_flagged(&self, mode: TurnMode) -> Option<Duration> {
        let counted = mode.0 & FLAG_TRACKS != 0;
        let finished = mode.0 & FLAG_FINISHED != 0;
        let took = (mode.t0() != 0 && (counted || finished))
            .then(|| now_nanos().saturating_sub(mode.t0() - 1));
        // The start is cleared before the length is added: a look that still
        // finds the turn in flight has not found it in the sum.
        if mode.0 & FLAG_STORED != 0 {
            self.cell.started.store(0, Ordering::Release);
        }
        #[cfg(test)]
        if let Some(look) = MID_END.with(std::cell::Cell::get) {
            look(self);
        }
        if let (true, Some(took)) = (counted, took) {
            // Single writer: the task that runs the turns.
            let busy = self.cell.busy.load(Ordering::Relaxed);
            self.cell
                .busy
                .store(busy.saturating_add(took), Ordering::Release);
        }
        took.filter(|_| finished).map(Duration::from_nanos)
    }

    /// The caller token a hook polls under: the identity of this clock when
    /// `mode` says sends that wait are recorded, otherwise `0`.
    #[inline]
    pub(crate) fn caller_token(&self, mode: TurnMode) -> u64 {
        if mode.deadlock() {
            self.id()
        } else {
            0
        }
    }

    /// The turns begun while turns were counted.
    #[allow(dead_code)]
    pub(crate) fn turns(&self) -> u64 {
        self.cell.turns.load(Ordering::Relaxed)
    }

    /// Clears the clock: no turn is in flight. A no-op (one relaxed load, no
    /// store) if no turn was ever recorded, which is always the case while
    /// the watchdog is off.
    pub(crate) fn end(&self) {
        if self.cell.started.load(Ordering::Relaxed) != 0 {
            self.cell.started.store(0, Ordering::Release);
        }
    }

    /// Returns the raw token: `0` when no turn is in flight (including
    /// whenever the watchdog is off), otherwise one plus the turn's start
    /// offset in nanoseconds since the epoch.
    #[cfg(feature = "telemetry")]
    pub(crate) fn token(&self) -> u64 {
        self.cell.started.load(Ordering::Relaxed)
    }

    /// Returns how long the current turn has been running, or `None` if no
    /// turn is in flight (including whenever the watchdog is off).
    #[cfg(feature = "telemetry")]
    pub(crate) fn elapsed(&self) -> Option<Duration> {
        let token = self.token();
        if token == 0 {
            return None;
        }
        let started_nanos = token - 1;
        Some(Duration::from_nanos(
            now_nanos().saturating_sub(started_nanos),
        ))
    }

    /// Returns the current token together with the elapsed time it implies,
    /// both derived from a single atomic load - unlike calling
    /// [`token`](Self::token) and [`elapsed`](Self::elapsed) separately,
    /// which reads the underlying cell twice and can therefore observe two
    /// different turns if the actor ends one and starts the next between
    /// the two loads. `None` if no turn is in flight (including whenever the
    /// watchdog is off).
    #[cfg(feature = "telemetry")]
    pub(crate) fn snapshot(&self) -> Option<(u64, Duration)> {
        let token = self.cell.started.load(Ordering::Relaxed);
        if token == 0 {
            return None;
        }
        let started_nanos = token - 1;
        let elapsed = Duration::from_nanos(now_nanos().saturating_sub(started_nanos));
        Some((token, elapsed))
    }

    /// One look at the clock for a snapshot row or the sweep. The start and
    /// the kind word are loaded before and after the other cells, and the
    /// look is kept only when both pairs agree, so the kind and the counts
    /// belong to the turn the start names: a kind never comes from another
    /// turn (the word's phase tells two turns apart even when the clock gave
    /// both one start), and a turn in flight is not yet in the busy time. An
    /// actor whose turns are shorter than a look reads as between turns, with
    /// its counts.
    #[cfg(feature = "telemetry")]
    pub(crate) fn view(&self) -> TurnView {
        const LOOKS: usize = 4;
        for _ in 0..LOOKS {
            let token = self.cell.started.load(Ordering::Acquire);
            let word = self.cell.message.load(Ordering::Acquire);
            let turns = self.cell.turns.load(Ordering::Acquire);
            let busy = self.cell.busy.load(Ordering::Acquire);
            #[cfg(test)]
            if let Some(between) = MID_VIEW.with(std::cell::Cell::take) {
                between(self);
            }
            if self.cell.started.load(Ordering::Acquire) != token
                || self.cell.message.load(Ordering::Acquire) != word
            {
                continue;
            }
            let index = word & !KIND_PHASE;
            let busy = Duration::from_nanos(busy);
            if token == 0 {
                return TurnView {
                    turns,
                    busy,
                    ..TurnView::default()
                };
            }
            let message = match index {
                0 => None,
                INDEX_OTHER => Some(KIND_OTHER),
                index => self.cell.kinds.get().and_then(|kinds| kinds.at(index - 1)),
            };
            return TurnView {
                token,
                in_turn: Some(Duration::from_nanos(now_nanos().saturating_sub(token - 1))),
                message,
                turns,
                busy,
            };
        }
        TurnView {
            turns: self.cell.turns.load(Ordering::Acquire),
            busy: Duration::from_nanos(self.cell.busy.load(Ordering::Acquire)),
            ..TurnView::default()
        }
    }
}

/// Holds an actor's turn clock for the run loop and clears the turn in flight
/// when the task ends on any path, an abort or the end of the runtime that
/// drops a hook's future mid-turn included, so no reader sees a turn that no
/// task runs.
#[derive(Debug)]
pub(crate) struct TurnGuard(TurnClock);

impl TurnGuard {
    /// A guard over `clock`.
    pub(crate) fn new(clock: TurnClock) -> Self {
        Self(clock)
    }
}

impl std::ops::Deref for TurnGuard {
    type Target = TurnClock;

    fn deref(&self) -> &TurnClock {
        &self.0
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// How a hook that returns a `Result` ended.
pub(crate) fn outcome_of<T, E>(result: &Result<Result<T, E>, PanicPayload>) -> TurnOutcome {
    match result {
        Ok(Ok(_)) => TurnOutcome::Returned,
        Ok(Err(_)) => TurnOutcome::Failed,
        Err(_) => TurnOutcome::Panicked,
    }
}

/// How a hook that returns no `Result` ended.
pub(crate) fn outcome_plain<T>(result: &Result<T, PanicPayload>) -> TurnOutcome {
    match result {
        Ok(_) => TurnOutcome::Returned,
        Err(_) => TurnOutcome::Panicked,
    }
}

/// Queues the `TurnFinished` event of a turn that began as `mode` says, when a
/// sink took the kind then. For every hook but a `handle` turn that went on,
/// each of which still owes the actor a step.
#[inline]
pub(crate) fn push_turn(
    record: &IncarnationRef,
    mode: TurnMode,
    took: Option<Duration>,
    hook: HookKind,
    outcome: TurnOutcome,
) {
    push_turn_of(record, mode, took, hook, None, outcome);
}

/// Queues the `TurnFinished` event of a `handle` turn, with the kind of the
/// message it took, when a sink took the kind then.
#[inline]
pub(crate) fn push_handle_turn(
    record: &IncarnationRef,
    mode: TurnMode,
    took: Option<Duration>,
    message: Option<&'static str>,
    outcome: TurnOutcome,
) {
    push_turn_of(record, mode, took, HookKind::Handle, message, outcome);
}

#[inline]
fn push_turn_of(
    record: &IncarnationRef,
    mode: TurnMode,
    took: Option<Duration>,
    hook: HookKind,
    message: Option<&'static str>,
    outcome: TurnOutcome,
) {
    if !mode.armed(EventKind::TurnFinished) {
        return;
    }
    push_about(record, None, EventKind::TurnFinished, |actor| {
        TelemetryEvent::TurnFinished {
            actor: std::borrow::Cow::Owned(actor.clone()),
            hook,
            took: took.unwrap_or_default(),
            outcome,
            message,
        }
    });
}

/// Queues the `RunFinished` event of the run still open when the loop exits,
/// which the stop sequence follows.
pub(crate) fn push_run(record: &IncarnationRef, takes: u32, started: std::time::Instant) {
    push_about(record, None, EventKind::RunFinished, |actor| {
        TelemetryEvent::RunFinished {
            actor: std::borrow::Cow::Owned(actor.clone()),
            takes,
            took: started.elapsed(),
        }
    });
}

#[cfg(feature = "telemetry")]
#[cfg(test)]
mod tests {
    use super::*;

    /// A clock whose watchdog is on, for tests that exercise actual timing.
    fn timed_clock() -> TurnClock {
        TurnClock::timed()
    }

    /// What every actor holds for its clock and what every event holds for
    /// its actor keep their size: the cell is five words, a table slot and
    /// the index, and a reference is an id, a number, a chain and the bit.
    #[test]
    fn the_cell_and_the_reference_keep_their_size() {
        assert_eq!(std::mem::size_of::<TurnCell>(), 64);
        assert_eq!(std::mem::size_of::<crate::telemetry::ActorRef>(), 40);
    }

    /// One look belongs to one turn. The writer is stepped by hand: a turn
    /// in flight is counted and is not yet in the busy time, its kind shows
    /// only after the turn named it, a callback that names none shows none
    /// from its first store on, an ended turn's length is in the sum, and a
    /// turn that was not counted adds nothing. Past the cap a kind reads as
    /// the one word the table keeps for the rest.
    #[cfg(feature = "telemetry")]
    #[test]
    fn a_look_belongs_to_one_turn() {
        let mode = Mode::new();
        mode.set_ctl(CTL_TRACK_TURNS, true);
        let clock = TurnClock::new(mode.clone());
        assert_eq!(clock.view(), TurnView::default(), "between turns");

        // A `handle` turn that names its kind after it began.
        let turn = clock.begin();
        assert!(turn.stored() && turn.tracks());
        let begun = clock.view();
        assert!(begun.in_turn.is_some());
        assert_eq!(
            (begun.turns, begun.message, begun.busy),
            (1, None, Duration::ZERO),
            "begun: counted, not named, not summed"
        );
        clock.show_message(Some("first"));
        assert_eq!(clock.view().message, Some("first"));
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(
            clock.end_timed(turn),
            None,
            "no sink takes the turn's event"
        );
        let idle = clock.view();
        assert_eq!((idle.in_turn, idle.message, idle.turns), (None, None, 1));
        assert!(
            idle.busy >= Duration::from_millis(2),
            "the ended turn is summed"
        );

        // Between the two stores of a counted turn's end, a look finds the
        // turn neither in flight and summed, nor summed twice.
        MID_END.with(|hook| {
            hook.set(Some(|clock| {
                let mid = clock.view();
                assert_eq!(mid.in_turn, None, "the start is cleared first");
                assert!(mid.busy < Duration::from_millis(40), "not yet summed");
            }));
        });
        let before = clock.view().busy;
        let outer = Instant::now();
        let turn = clock.begin();
        std::thread::sleep(Duration::from_millis(50));
        clock.end_timed(turn);
        let outer = outer.elapsed();
        MID_END.with(|hook| hook.set(None));
        let idle = clock.view();
        let added = idle.busy - before;
        assert!(added >= Duration::from_millis(50), "summed after the end");
        assert!(added <= outer, "summed once: {added:?} of {outer:?}");

        // A turn ends and the next begins between the two reads of a look,
        // and the clock gives both the same start: the look does not join the
        // first turn's kind to the second, which names none.
        let first = clock.begin();
        clock.show_message(Some("first"));
        let same_start = clock.cell.started.load(Ordering::Relaxed);
        MID_VIEW.with(|hook| {
            hook.set(Some(|clock| {
                let token = clock.cell.started.load(Ordering::Relaxed);
                clock.end();
                clock.begin();
                clock.cell.started.store(token, Ordering::Release);
            }));
        });
        let look = clock.view();
        assert_eq!(look.token, same_start, "the second turn has the same start");
        assert_eq!(look.message, None, "the second turn names no kind");
        let _ = first;
        clock.end();

        // A callback that names none: the earlier kind never shows as its own.
        let hook = clock.begin();
        let inside = clock.view();
        assert_eq!((inside.turns, inside.message), (5, None));
        assert_eq!(inside.busy, idle.busy, "a turn in flight is not in the sum");
        clock.end_timed(hook);

        // The table tells 64 kinds apart, by text, and one word past that.
        let turn = clock.begin();
        for n in 0..KINDS_CAP + 2 {
            let kind: &'static str = Box::leak(format!("kind-{n}").into_boxed_str());
            clock.show_message(Some(kind));
            let again: &'static str = Box::leak(format!("kind-{n}").into_boxed_str());
            clock.show_message(Some(again));
            // "first" took the first place.
            let want = if n + 1 < KINDS_CAP { kind } else { KIND_OTHER };
            assert_eq!(clock.view().message, Some(want), "kind {n}");
        }
        clock.show_message(None);
        assert_eq!(clock.view().message, None);
        clock.end_timed(turn);

        // A timed turn that is not counted adds to neither count.
        mode.set_ctl(CTL_TRACK_TURNS, false);
        mode.set_ctl(CTL_WATCHDOG, true);
        let counted = clock.view();
        let turn = clock.begin();
        assert!(turn.stored() && !turn.tracks());
        assert!(clock.view().in_turn.is_some());
        clock.end_timed(turn);
        let after = clock.view();
        assert_eq!((after.turns, after.busy), (counted.turns, counted.busy));

        // A size the actor reports is kept as given.
        assert_eq!(clock.reported_memory(), None);
        clock.report_memory(0);
        assert_eq!(clock.reported_memory(), Some(0));
        clock.report_memory(4096);
        assert_eq!(clock.reported_memory(), Some(4096));
    }
}
