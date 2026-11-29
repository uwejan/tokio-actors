//! The read-only view of one actor that a system snapshot returns.

use std::time::Duration;

use super::actor_ref::ActorRef;
use crate::types::ActorStatus;

/// What a system snapshot reports about one actor.
///
/// Needs the `telemetry` feature, which is on by default.
#[derive(Clone, Debug)]
pub struct ActorRecord {
    /// The incarnation, with its ancestors.
    pub actor: ActorRef,
    /// Its registered name.
    pub name: Option<String>,
    /// Its status when the snapshot read it.
    pub status: ActorStatus,
    /// The type name of the actor value.
    pub type_name: &'static str,
    /// The label the actor set for itself.
    pub label: Option<String>,
    /// The messages queued in its mailbox and the slots reserved by senders.
    pub mailbox_len: usize,
    /// The capacity of its mailbox.
    pub mailbox_capacity: usize,
    /// The messages queued in its priority lane.
    pub priority_len: usize,
    /// The capacity of its priority lane; 0 when it has none.
    pub priority_capacity: usize,
    /// The number of child specs it holds: a child that is down or waiting
    /// for a restart counts until its spec is deleted.
    pub child_count: usize,
    /// How long its current turn has run, when turns are timed (turn tracking,
    /// a turn warning threshold or a monitor's `long_schedule`).
    pub in_turn: Option<Duration>,
    /// The actor a send of this actor waits on, when waits are tracked.
    pub waiting_on: Option<ActorRef>,
    /// Whether the actor is suspended and takes no message.
    pub suspended: bool,
    /// The callbacks this incarnation has begun while
    /// [turn tracking](crate::system::ActorSystem::set_turn_tracking) was on,
    /// the one in flight included: `handle` turns and every other callback
    /// (a start or stop hook, `on_child_stopped`, `on_idle`, the map of a
    /// trapped link exit, a `sys` request that reads or changes its value, a
    /// `format_status` call, a start through a `SupervisorRef`). While a turn
    /// runs this is that turn's number, the one
    /// [`ActorEnded::failed_turn`](crate::telemetry::TelemetryEvent::ActorEnded)
    /// names when the turn fails. `None` while tracking is off; a restarted
    /// actor counts from zero. The `sys` statistics count `handle` turns only.
    pub turns: Option<u64>,
    /// The summed length of the counted callbacks that have ended. The turn
    /// in flight is not in it (its time so far is `in_turn`), and a row never
    /// holds one turn in both; a turn that ended as the row was read may be
    /// in neither until the next look. `None` while turn tracking is off.
    pub busy: Option<Duration>,
    /// The kind of the message the `handle` turn in flight took, as
    /// [`Actor::MESSAGE_KIND`](crate::actor::Actor::MESSAGE_KIND) names it;
    /// for a state machine's engine step, the kind of the event the step
    /// took. Read with the turn's start, so it is the kind of the turn
    /// `in_turn` times. `None` when no turn is in flight, when the callback
    /// in flight is not `handle`, when the actor names no kinds, and while
    /// turns are not timed (the conditions of `in_turn`). An actor that names
    /// more than 64 kinds reads `other` for the ones past that.
    pub turn_message: Option<&'static str>,
    /// The size, in bytes, the actor last reported for itself with
    /// [`set_reported_memory`](crate::actor::context::ActorContext::set_reported_memory):
    /// the actor's own figure, never measured by the crate. `None` until it
    /// reports; it needs no switch.
    pub reported_memory: Option<usize>,
    pub(crate) coupling: CouplingInfo,
}

impl ActorRecord {
    /// Number of monitors this actor holds that have not yet been delivered
    /// or revoked.
    pub fn monitors(&self) -> usize {
        self.coupling.monitors
    }

    /// Number of monitors other actors hold on this actor's run that have
    /// not fired or been revoked.
    pub fn monitored_by(&self) -> usize {
        self.coupling.monitored_by
    }

    /// Number of links this actor holds that have not been delivered or
    /// cancelled.
    pub fn links(&self) -> usize {
        self.coupling.links
    }

    /// Number of process-group memberships this actor holds, a membership
    /// joined twice counting twice.
    pub fn pg_groups(&self) -> usize {
        self.coupling.pg_groups
    }

    /// Number of group and scope monitors this actor holds that have not
    /// been revoked.
    pub fn group_monitors(&self) -> usize {
        self.coupling.group_monitors
    }
}

/// Counts of the couplings of an actor, read from its incarnation's shared
/// block by the snapshot, without asking the actor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CouplingInfo {
    pub(crate) monitors: usize,
    pub(crate) monitored_by: usize,
    pub(crate) links: usize,
    pub(crate) pg_groups: usize,
    pub(crate) group_monitors: usize,
}

impl CouplingInfo {
    /// The counts the incarnation behind `record` shows now: the lengths of
    /// its own signal tables as it last recorded them, the monitors other
    /// actors hold on it and its group memberships. Leaf locks only, and no
    /// signal cell is made for an incarnation that has none.
    pub(crate) fn of(record: &crate::actor::incarnation::IncarnationRef) -> Self {
        let [monitors, links, group_monitors] = record.coupling();
        Self {
            monitors: monitors as usize,
            monitored_by: record.monitored_by(),
            links: links as usize,
            pg_groups: record.pg_joined(),
            group_monitors: group_monitors as usize,
        }
    }
}
