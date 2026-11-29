//! Typed events about the actors of a system: their ends, stop requests,
//! supervision decisions and helper tasks, with each actor's ancestry.
//!
//! Delivery needs the `telemetry` feature, which is on by default. Without
//! it this module keeps its event and filter types, no handler or
//! subscription can be made, and no event is produced.
//!
//! # The events: who receives each and whom it names
//!
//! A hot kind is raised on the path of a turn, a run or a timer and reaches
//! handlers (`ActorSystem::attach_telemetry`) only; every other kind reaches
//! handlers and subscriptions (`ActorContext::subscribe`).
//! [`EventKind::is_hot`] answers it in code. The actor an event names
//! ([`TelemetryEvent::subject`]) is an [`ActorRef`]: its id, its incarnation
//! number, the supervisors above it ([`ActorRef::ancestors`], parent first:
//! the chain of supervision and nothing else) and whether it is sensitive
//! ([`ActorRef::sensitive`]). An event that names no actor reaches a
//! subscription of the whole system only.
//!
//! | Kind | Reaches | Names |
//! |---|---|---|
//! | `ActorSpawned`, `ActorStarted`, `StopRequested`, `KillStep`, `ActorEnded` | handlers and subscriptions | the actor; `ActorEnded` also carries `last_message` and `failed_turn` |
//! | `ChildDied`, `RestartBudget`, `RestartAttempt`, `Unresponsive` | handlers and subscriptions | the child, with its supervisor in `supervisor` |
//! | `TurnStuck`, `MailboxBacklog` | handlers, subscriptions and the system monitor | the actor; `TurnStuck` also carries the kind of the turn's message |
//! | `SenderWaited` | handlers and subscriptions | the actor whose mailbox the send waited on |
//! | `TurnFinished`, `RunFinished`, `TimerTick`, `Trace` | handlers only (hot) | the actor |
//! | `SpawnRefused`, `WaitCycle`, `HelperEnded`, `HandlerDetached`, `Dropped` | handlers and subscriptions of the whole system | no actor; a cycle lists its members, a helper its owner |
//!
//! ## The words of a turn
//!
//! [`HookKind`] names the callback a turn ran and [`TurnOutcome`] how it
//! ended:
//!
//! | `HookKind` | Callback |
//! |---|---|
//! | `PreStart`, `OnStarted` | the two start hooks |
//! | `Handle` | `handle`, for a message, a notice mapped to a message or a state machine's step |
//! | `PreStop`, `OnStopped` | the two stop hooks |
//! | `OnChildStopped` | a supervisor's callback for a child's end |
//! | `OnIdle` | the idle hook |
//! | `Sys` | a closure run on the actor's task at a system boundary: `inspect`, `replace_state`, a `format_status` call, a `SupervisorRef` start |
//!
//! `TurnOutcome` is `Returned` for `Ok`, `Failed` for an `Err` and `Panicked`
//! for a panic. A message kind (`message` on `TurnFinished` and `TurnStuck`,
//! `last_message` on `ActorEnded`, `turn_message` on a snapshot row, `kind`
//! on the `sys` log's `MessageIn`) is not one of these words unless the
//! actor chose it: it is the name the actor's own `MESSAGE_KIND` gives the
//! message. The crate adds three names of its own: `panicked` when the
//! function that names kinds panicked; `step` for a state machine's engine
//! step, in the `sys` log and, on a snapshot row or a stuck report, until the
//! step takes its event from the machine's queue; and `other` on a snapshot
//! row or a stuck report for a kind past the 64 one incarnation is told apart
//! by.
//!
//! ## What reads an actor from outside
//!
//! | Read | Gives | Asks the actor |
//! |---|---|---|
//! | `ActorSystem::snapshot` | one row per actor: status, mailbox, the size it reported and whether it is sensitive; while turns are timed, the turn in flight and its message kind; while turn tracking is on, the callbacks counted and their summed time; while wait-cycle detection is on, the actor it waits on | no: a stuck actor does not delay it |
//! | `ActorHandle::get_status` | status, mailbox and the actor's own `format_status` text | yes, at its next turn boundary |
//! | `sys().statistics()` | the `handle` turns and messages the actor itself counted | yes, and statistics must be on |
//!
//! A snapshot row whose supervisor has left the system's registry, and whose
//! identity was not recorded at its spawn, is built without it: its reference
//! then starts the chain at the row itself.
//!
//! # The crash report
//!
//! With the `tracing` feature, an actor that ends with a failure, or with
//! its supervisor's death, writes one error line on the `tokio_actors::crash`
//! target with `report = "crash_report"` and these fields beside the four
//! below: `reason`, `last_message` (the
//! kind of the message whose `handle` turn failed), `failed_turn` (that
//! turn's number, while turn tracking was on), `state` (the actor's
//! `format_status` text, never for a sensitive actor) and `log` (the entries
//! of its `sys` log).
//!
//! # Fields of the `tracing` output
//!
//! With the `tracing` feature, a log statement about one actor carries these
//! fields, except the statements named below:
//!
//! | Field | Value |
//! |---|---|
//! | `actor_id` | the actor's id |
//! | `actor_name` | its registered name, empty for an anonymous actor |
//! | `incarnation` | its incarnation number |
//! | `system` | the name of its system |
//!
//! A statement that names a supervisor and a child carries `supervisor`,
//! `child` and `incarnation` instead. A statement written where only the
//! actor's id is known (the panic of a waker the crate wakes, a helper task's
//! panic, a panic discarded while the actor's end drops its mail, a drop that
//! panics at the abort or the unwind of the actor's task) carries `actor_id`
//! alone. The other statements carry the fields of an actor that was spawned
//! while a sink took events or a subscriber wanted its span or any of its
//! statements.
//!
//! Each actor's task runs inside a span named `actor` at debug level, with no
//! parent, carrying `actor.id`, `actor.name`, `actor.incarnation` and
//! `system`. The span is created at the spawn only when a subscriber is
//! interested in it, and is entered on every poll of the task. The report of
//! a child that ended unexpectedly while its supervisor stopped it is an
//! error on the `tokio_actors::supervisor` target, with the `report` field
//! `shutdown_error`.
//!
//! Crash, supervisor and progress reports are statements of their own: they
//! raise no event and run no handler, and nothing is formatted for them unless
//! a subscriber takes their target and level. The `format_status` call a crash
//! report makes is a turn of kind `Sys` like any other.
//!
//! * An actor that ends with a failure, or with the death of its supervisor,
//!   writes one error on the `tokio_actors::crash` target with its id, name,
//!   incarnation, system, reason, the text its `format_status` returns and
//!   the entries of its log, as an Erlang/OTP process that crashes writes its
//!   crash report. When the end came from a `handle` turn that failed (in
//!   the message loop, or a notice delivered at the stop whose failure
//!   became the reason) and the actor names its kinds with
//!   [`Actor::MESSAGE_KIND`](crate::actor::Actor::MESSAGE_KIND), the report's
//!   `last_message` field names the kind of that turn's message, where
//!   Erlang/OTP's report prints the last message itself; a turn whose
//!   handler stops its own actor and returns `Ok` is not a failed turn and
//!   names no message. The [`ActorEnded`](TelemetryEvent::ActorEnded) event
//!   carries the same name in its `last_message` field, which needs the
//!   `telemetry` feature and not `tracing`: a handler reads the kind as a
//!   value. An end by `Graceful`, `ParentRequest` or `Cancelled`, and a
//!   `Kill`, writes no report, and `format_status` is called for the report only
//!   when a subscriber takes the target.
//! * A supervisor writes, on the `tokio_actors::supervisor` target with a
//!   `report` field, `child_terminated` for every exit of a permanent child
//!   and for every exit of a transient or temporary one that is not clean
//!   ([`StopReason::is_normal`](crate::StopReason::is_normal)), the reading
//!   a transient child's restart decision makes; `start_error` for a child that fails to
//!   start or whose `spawn_child` is refused; and
//!   `reached_max_restart_intensity` once, at the charge that exhausts its
//!   budget; all at error, as the reports of the Erlang/OTP supervisor are.
//!   It writes `progress` at info for a restart it decided and at debug for a
//!   child started or restarted by a call.
//! * The statements that carry an actor's identity fields print the word
//!   `error` or `panic`, and not the text of the failure, for a sensitive
//!   actor.

#[allow(dead_code)]
mod actor_ref;
#[allow(dead_code)]
mod event;
#[cfg_attr(not(feature = "telemetry"), path = "off/handlers.rs")]
#[allow(dead_code)]
pub(crate) mod handlers;
#[cfg_attr(not(feature = "telemetry"), path = "off/hot.rs")]
#[allow(dead_code)]
mod hot;
#[allow(dead_code)]
mod identity;
#[allow(dead_code)]
mod mode;
#[cfg(feature = "telemetry")]
#[allow(dead_code)]
pub(crate) mod monitor;
#[cfg_attr(not(feature = "telemetry"), path = "off/pump.rs")]
#[allow(dead_code)]
mod pump;
#[cfg(feature = "telemetry")]
#[allow(dead_code)]
mod record;
#[allow(dead_code)]
pub(crate) mod reports;
#[cfg_attr(not(feature = "telemetry"), path = "off/sinks.rs")]
#[allow(dead_code)]
mod sinks;
#[allow(dead_code)]
mod span;
#[allow(dead_code)]
pub(crate) mod subscription;
#[allow(dead_code)]
pub(crate) mod token;
#[cfg_attr(not(feature = "telemetry"), path = "off/wait_graph.rs")]
#[allow(dead_code)]
pub(crate) mod wait_graph;

#[cfg(test)]
#[cfg(feature = "telemetry")]
mod events_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod gate_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod lifecycle_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod mode_word_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod pump_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod quiescence_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod sender_wait_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod snapshot_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod subscription_life_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod timer_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod turn_state_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod turn_tests;
#[cfg(test)]
#[cfg(feature = "telemetry")]
mod wait_cycle_tests;

pub use actor_ref::ActorRef;
#[allow(unused_imports)]
pub(crate) use actor_ref::UNKNOWN_INCARNATION;
pub use event::{
    AttemptOutcome, EventKind, HelperEnd, HelperKind, HookKind, KillStepKind, KindSet,
    RaiseOutcome, StopOrigin, TelemetryEvent, TurnOutcome, WaitOutcome,
};
#[cfg(feature = "telemetry")]
pub use monitor::{LongQueue, MonitorConfig, MonitorError, MonitorSettings};
#[cfg(feature = "telemetry")]
pub use record::ActorRecord;
#[cfg(feature = "telemetry")]
#[allow(unused_imports)]
pub(crate) use record::CouplingInfo;
pub use subscription::{
    Delivery, Filter, Scope, SubscriptionId, SubscriptionNotice, MAX_SUBSCRIPTION_QUEUE,
};

#[allow(unused_imports)]
pub(crate) use hot::HotCache;
#[allow(unused_imports)]
pub(crate) use identity::{
    armed_for, death_claim, death_decided, death_landed, emit_hot, engaged_for, group_pending,
    identity_for, push_about, push_for, set_label, stage_about, supervisor_of, supervisor_ref,
    with_mode, Birth, Identity, PublishTo, Staged,
};
#[cfg(feature = "tracing")]
pub(crate) use identity::{log_fields, LogFields};
#[cfg(feature = "telemetry")]
pub use mode::SwitchHold;
#[allow(unused_imports)]
pub(crate) use mode::{
    Mode, ModeOwner, CLASS_MASK, CTL_DEADLOCK, CTL_TRACK_TURNS, CTL_WATCHDOG, RESOLVING,
};
#[allow(unused_imports)]
pub(crate) use span::{ActorSpan, SpawnTraced};

#[cfg(test)]
#[cfg(feature = "telemetry")]
#[allow(unused_imports)]
pub(crate) use sinks::test_sink::TestSinkGuard;

/// The identity recorded for the incarnation behind `record` in `system`.
#[cfg(test)]
pub(crate) fn identity_of(
    system: &crate::system::ActorSystem,
    record: &crate::actor::incarnation::IncarnationRef,
) -> Option<std::sync::Arc<Identity>> {
    system.telemetry_mode().find(record.key())
}
