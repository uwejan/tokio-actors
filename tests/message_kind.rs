#![cfg(all(feature = "telemetry", feature = "sys"))]
//! The kind of the message a turn took, in each place the crate reports it:
//! the `TurnFinished` event of a `handle` turn, the `sys` log's `MessageIn`
//! entry and, for the turn whose failure ends the actor, the `ActorEnded`
//! event's `last_message` and, with the `tracing` feature, the crash report's
//! field of that name. The rows cover an actor that names its kinds, one that
//! names none, a kind function that panics, and the behaviour forms, which
//! name theirs through their own traits.

use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio_actors::event::{EventHandler, EventManager, EventManagerRef, Handled};
use tokio_actors::statem::{StateMachine, StatemActor, StatemContext, StatemEvent, Transition};
use tokio_actors::sys::{DebugEvent, DebugOptions};
use tokio_actors::telemetry::{EventKind, HookKind, KindSet, TelemetryEvent};
use tokio_actors::{
    actor::context::ActorContext, Actor, ActorError, ActorExt, ActorId, ActorResult, ActorSystem,
    Behavior, BehaviorActor, BehaviorContext, Next,
};

mod common;

/// The messages of the actor that names its kinds: `Odd`'s kind function
/// panics, `Fail` and `Boom` end the actor.
enum Task {
    Ask,
    Odd,
    Fail,
    Boom,
}

struct Agent;

impl Actor for Agent {
    type Message = Task;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Task) -> &'static str> = Some(|task| match task {
        Task::Ask => "ask",
        Task::Odd => panic!("no kind for this message"),
        Task::Fail => "fail",
        Task::Boom => "boom",
    });

    async fn handle(&mut self, task: Task, _: &mut ActorContext<Self>) -> ActorResult<()> {
        match task {
            Task::Ask | Task::Odd => Ok(()),
            Task::Fail => Err(ActorError::user("the handler failed")),
            Task::Boom => panic!("the handler panicked"),
        }
    }
}

/// An actor that names no kind.
struct Plain;

impl Actor for Plain {
    type Message = u32;
    type Response = ();

    async fn handle(&mut self, _: u32, _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }
}

/// A behavior that names its kinds.
struct Gate;

impl Behavior for Gate {
    type Message = bool;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&bool) -> &'static str> =
        Some(|open| if *open { "open" } else { "close" });

    fn handle(self, _: bool, _: &mut BehaviorContext<'_, Self>) -> (Next<Self>, ()) {
        (Next::Become(Gate), ())
    }
}

/// A machine that postpones a knock, and a kick, until the door is open; the
/// kick then breaks it.
struct Door;

#[derive(Clone, PartialEq)]
enum Side {
    Shut,
    Open,
}

enum Push {
    Knock,
    Kick,
    Open,
}

impl StateMachine for Door {
    type State = Side;
    type Event = Push;
    type Call = ();
    type Reply = bool;
    type TimerName = ();

    const EVENT_KIND: Option<fn(&Push) -> &'static str> = Some(|push| match push {
        Push::Knock => "knock",
        Push::Kick => "kick",
        Push::Open => "open",
    });
    const CALL_KIND: Option<fn(&()) -> &'static str> = Some(|_| "peek");

    fn handle_event(
        &mut self,
        side: &Side,
        event: StatemEvent<Self>,
        cx: &mut StatemContext<'_, Self>,
    ) -> Transition<Side> {
        match (side, event) {
            (Side::Shut, event @ StatemEvent::Cast(Push::Knock | Push::Kick)) => {
                assert!(cx.postpone(event).is_ok(), "the event waits for the door");
                Transition::Keep
            }
            (Side::Open, StatemEvent::Cast(Push::Kick)) => panic!("the door broke"),
            (_, StatemEvent::Cast(Push::Open)) => Transition::Next(Side::Open),
            (side, StatemEvent::Call((), to)) => {
                cx.reply(to, *side == Side::Open);
                Transition::Keep
            }
            _ => Transition::Keep,
        }
    }
}

/// A handler that keeps every event.
struct Keep;

impl EventHandler for Keep {
    type Event = String;
    type Call = ();
    type Reply = ();

    fn handle_event(&mut self, _: &String) -> Handled {
        Handled::Keep
    }
}

type Turns = UnboundedReceiver<(ActorId, HookKind, Option<&'static str>)>;

/// A system whose `TurnFinished` events reach the returned receiver.
fn watched(name: &str) -> (std::sync::Arc<ActorSystem>, Turns) {
    let system = ActorSystem::create(format!("message-kind-{name}-{}", uuid::Uuid::new_v4()))
        .expect("a fresh system name");
    let (tx, rx) = unbounded_channel();
    assert!(system.attach_telemetry(
        "kinds",
        KindSet::of(&[EventKind::TurnFinished]),
        move |event| {
            if let TelemetryEvent::TurnFinished {
                actor,
                hook,
                message,
                ..
            } = event
            {
                let _ = tx.send((actor.id().clone(), *hook, *message));
            }
        }
    ));
    (system, rx)
}

/// The kinds of the next `n` `handle` turns of `id`, leaving out an engine
/// step that took no event; every turn of another hook names no message.
async fn handle_kinds(turns: &mut Turns, id: &ActorId, n: usize) -> Vec<Option<&'static str>> {
    let mut kinds = Vec::new();
    while kinds.len() < n {
        let (of, hook, message) = tokio::time::timeout(Duration::from_secs(30), turns.recv())
            .await
            .expect("a turn within the bound")
            .expect("the sink stays attached");
        if &of != id {
            continue;
        }
        if hook != HookKind::Handle {
            assert_eq!(message, None, "a {hook:?} turn names no message");
        } else if message != Some("step") {
            kinds.push(message);
        }
    }
    kinds
}

/// Each form reports the kinds it names, in turn order, on `TurnFinished`.
#[test]
fn each_handle_turn_reports_the_kind_its_actor_names() {
    common::run(2, async {
        let mut seen = Vec::new();

        let (system, mut turns) = watched("agent");
        let agent = Agent.spawn().on_system(&system).await.unwrap();
        agent.send(Task::Ask).await.unwrap();
        agent.send(Task::Odd).await.unwrap();
        agent.send(Task::Ask).await.unwrap();
        let kinds = handle_kinds(&mut turns, agent.id(), 3).await;
        seen.push((
            "names kinds, one panics",
            kinds,
            vec![Some("ask"), Some("panicked"), Some("ask")],
        ));

        // A turn that fails names its kind too: an `Err`, then a panic.
        for (row, task, kind) in [
            ("failing turn, Err", Task::Fail, "fail"),
            ("failing turn, panic", Task::Boom, "boom"),
        ] {
            let (system, mut turns) = watched("failing");
            let agent = Agent.spawn().on_system(&system).await.unwrap();
            assert!(agent.send(task).await.is_err(), "row {row}: the turn fails");
            seen.push((
                row,
                handle_kinds(&mut turns, agent.id(), 1).await,
                vec![Some(kind)],
            ));
        }

        let (system, mut turns) = watched("plain");
        let plain = Plain.spawn().on_system(&system).await.unwrap();
        plain.send(1).await.unwrap();
        plain.send(2).await.unwrap();
        seen.push((
            "names none",
            handle_kinds(&mut turns, plain.id(), 2).await,
            vec![None, None],
        ));

        let (system, mut turns) = watched("behavior");
        let gate = BehaviorActor::new(Gate)
            .spawn()
            .on_system(&system)
            .await
            .unwrap();
        gate.send(true).await.unwrap();
        gate.send(false).await.unwrap();
        let kinds = handle_kinds(&mut turns, gate.id(), 2).await;
        seen.push(("behavior", kinds, vec![Some("open"), Some("close")]));

        let (system, mut turns) = watched("statem");
        let door = StatemActor::new(Door, Side::Shut)
            .spawn()
            .on_system(&system)
            .await
            .unwrap();
        door.cast(Push::Knock).await.unwrap();
        door.cast(Push::Open).await.unwrap();
        assert!(door.call(()).await.unwrap(), "the door is open");
        let kinds = handle_kinds(&mut turns, door.id(), 4).await;
        seen.push((
            "state machine, the knock retried by a step",
            kinds,
            vec![Some("knock"), Some("open"), Some("knock"), Some("peek")],
        ));

        let (system, mut turns) = watched("manager");
        let manager = EventManager::<String>::new()
            .spawn()
            .on_system(&system)
            .await
            .unwrap();
        let events = EventManagerRef::of(&manager);
        events.add_handler(Keep).await.unwrap();
        events.sync_notify("one".to_string()).await.unwrap();
        let kinds = handle_kinds(&mut turns, manager.id(), 2).await;
        seen.push((
            "event manager",
            kinds,
            vec![Some("add_handler"), Some("sync_notify")],
        ));

        for (row, got, want) in seen {
            assert_eq!(got, want, "row {row}");
        }
    });
}

/// The `sys` log names the kind of each message it records.
#[test]
fn the_sys_log_names_the_kind_of_each_message() {
    common::run(2, async {
        let agent = Agent
            .spawn()
            .debug(DebugOptions::default().log(8))
            .await
            .unwrap();
        agent.send(Task::Ask).await.unwrap();
        agent.send(Task::Odd).await.unwrap();
        let plain = Plain
            .spawn()
            .debug(DebugOptions::default().log(8))
            .await
            .unwrap();
        plain.send(7).await.unwrap();
        let kinds = |log: Vec<tokio_actors::sys::DebugEntry>| -> Vec<Option<&'static str>> {
            log.into_iter()
                .filter_map(|entry| match entry.event {
                    DebugEvent::MessageIn { kind, .. } => Some(kind),
                    _ => None,
                })
                .collect()
        };
        let agent_log = agent.sys().log().await.unwrap().expect("the log is on");
        let plain_log = plain.sys().log().await.unwrap().expect("the log is on");
        assert_eq!(kinds(agent_log), vec![Some("ask"), Some("panicked")]);
        assert_eq!(kinds(plain_log), vec![None]);
    });
}

#[cfg(feature = "tracing")]
#[path = "common/capture.rs"]
mod capture;

/// The end of an actor names the kind of the message whose turn failed, and
/// only that, in both places that carry it: the `ActorEnded` event and, with
/// the `tracing` feature, the crash report's `last_message` field, which
/// agree on every row. A failure outside a `handle` turn, an actor that names
/// no kind and a `Kill` that outranks the failed turn name none; a `Kill`
/// writes no crash report. A sensitive actor's end names its kind too, and a
/// state machine's end names the event its failed turn took from the
/// machine's own queue.
///
/// The end also names the number of that failed turn among the callbacks the
/// incarnation began while turn tracking was on (`failed_turn`), by the same
/// rule and in the same two places: an actor that names no kind still reports
/// the turn, a failing notice at the stop does not replace the turn that
/// already failed, and with tracking off the end names none.
#[test]
fn the_end_names_the_message_whose_turn_failed() {
    #[cfg(feature = "tracing")]
    capture::install();
    common::run(2, async {
        let system = ActorSystem::create(format!("message-kind-crash-{}", uuid::Uuid::new_v4()))
            .expect("a fresh system name");
        system.set_turn_tracking(true);
        let (tx, mut ends) = unbounded_channel();
        assert!(system.attach_telemetry(
            "ends",
            KindSet::of(&[EventKind::ActorEnded]),
            move |event| {
                if let TelemetryEvent::ActorEnded {
                    actor,
                    reason,
                    last_message,
                    failed_turn,
                    ..
                } = event
                {
                    let _ = tx.send((
                        actor.id().clone(),
                        reason.clone(),
                        *last_message,
                        *failed_turn,
                    ));
                }
            }
        ));
        // A failed turn whose number the row does not script.
        const ANY: Option<u64> = Some(0);
        // The row, the kind its end names, whether the end is a failure, which
        // writes one crash report (the other rows end by `Kill`), and the
        // number of the failed turn: the two start hooks count as the first
        // two callbacks of an incarnation, so the rows that script every
        // message of their actor name an exact turn.
        let rows: [(&str, Option<&str>, bool, Option<u64>); 11] = [
            ("handle returns Err", Some("fail"), true, Some(4)),
            ("handle panics", Some("boom"), true, ANY),
            ("sensitive, handle returns Err", Some("fail"), true, ANY),
            ("pre_stop panics after a turn", None, true, None),
            ("names none", None, true, ANY),
            (
                "a failed turn, then a failing notice at the stop",
                Some("watch_and_fail"),
                true,
                Some(3),
            ),
            (
                "a handler stops its own actor, then a failing notice",
                Some("gone"),
                true,
                ANY,
            ),
            ("a handler that stops its own actor", None, true, None),
            ("a Kill outranks a failed turn", None, false, None),
            (
                "a state machine's retried event panics",
                Some("kick"),
                true,
                ANY,
            ),
            ("tracking off, handle returns Err", Some("fail"), true, None),
        ];
        for (row, want, failed, turn) in rows {
            system.set_turn_tracking(!row.starts_with("tracking off"));
            let name = format!("message-kind-{}", uuid::Uuid::new_v4());
            match row {
                "handle returns Err"
                | "handle panics"
                | "sensitive, handle returns Err"
                | "tracking off, handle returns Err" => {
                    let mut spawn = Agent.spawn().named(name.clone()).on_system(&system);
                    if row.starts_with("sensitive") {
                        spawn = spawn.sensitive();
                    }
                    let agent = spawn.await.unwrap();
                    agent.send(Task::Ask).await.unwrap();
                    let task = if row == "handle panics" {
                        Task::Boom
                    } else {
                        Task::Fail
                    };
                    assert!(agent.send(task).await.is_err(), "row {row}: the turn fails");
                }
                "a failed turn, then a failing notice at the stop"
                | "a handler stops its own actor, then a failing notice"
                | "a handler that stops its own actor" => {
                    let peer = Plain.spawn().on_system(&system).await.unwrap();
                    let watcher = Watcher
                        .spawn()
                        .named(name.clone())
                        .on_system(&system)
                        .await
                        .unwrap();
                    match row {
                        "a failed turn, then a failing notice at the stop" => {
                            let sent = watcher.send(Note::WatchAndFail(peer)).await;
                            assert!(sent.is_err(), "row {row}: the turn fails");
                        }
                        "a handler stops its own actor, then a failing notice" => {
                            watcher.send(Note::Watch(peer)).await.unwrap();
                        }
                        _ => {
                            let _ = watcher.send(Note::Quit).await;
                        }
                    }
                }
                "pre_stop panics after a turn" => {
                    let stopper = Stopper
                        .spawn()
                        .named(name.clone())
                        .on_system(&system)
                        .await
                        .unwrap();
                    stopper.send(Task::Ask).await.unwrap();
                    let _ = stopper.stop(tokio_actors::StopReason::Graceful).await;
                }
                "a Kill outranks a failed turn" => {
                    // The grace is long, so the actor ends by reading the
                    // `Kill` at the end of its failed turn, never by an abort.
                    let doomed = Doomed(system.clone(), name.clone())
                        .spawn()
                        .named(name.clone())
                        .on_system(&system)
                        .kill_grace(Duration::from_secs(60))
                        .await
                        .unwrap();
                    assert!(
                        doomed.send(Task::Fail).await.is_err(),
                        "row {row}: the turn fails"
                    );
                }
                "a state machine's retried event panics" => {
                    // The kick waits while the door is shut; opening the door
                    // retries it in a turn of its own, whose message is the
                    // machine's step, and that turn panics.
                    let door = StatemActor::new(Door, Side::Shut)
                        .spawn()
                        .named(name.clone())
                        .on_system(&system)
                        .await
                        .unwrap();
                    door.cast(Push::Kick).await.unwrap();
                    let _ = door.cast(Push::Open).await;
                }
                _ => {
                    let failing = Failing
                        .spawn()
                        .named(name.clone())
                        .on_system(&system)
                        .await
                        .unwrap();
                    assert!(failing.send(1).await.is_err(), "row {row}: the turn fails");
                }
            }
            let (reason, last_message, failed_turn) = loop {
                let (id, reason, last_message, failed_turn) =
                    tokio::time::timeout(Duration::from_secs(60), ends.recv())
                        .await
                        .expect("the end within the bound")
                        .expect("the sink stays attached");
                if id.as_str() == name {
                    break (reason, last_message, failed_turn);
                }
            };
            assert_eq!(last_message, want, "row {row}: the end event");
            if turn == ANY {
                assert!(
                    failed_turn.is_some_and(|n| n > 2),
                    "row {row}: the failed turn, {failed_turn:?}"
                );
            } else {
                assert_eq!(failed_turn, turn, "row {row}: the failed turn");
            }
            assert_eq!(
                matches!(reason, tokio_actors::StopReason::Kill),
                !failed,
                "row {row}: ended with {reason:?}"
            );
            #[cfg(feature = "tracing")]
            {
                capture::until("the actor's end line", || capture::ended(&name)).await;
                let reports = capture::events(|seen| {
                    seen.target == "tokio_actors::crash"
                        && seen.field("actor_id") == Some(name.as_str())
                });
                assert_eq!(
                    reports.len(),
                    usize::from(failed),
                    "row {row}: crash reports, {reports:?}"
                );
                if let Some(report) = reports.first() {
                    assert_eq!(
                        report.field("last_message"),
                        want,
                        "row {row}: the crash report"
                    );
                    assert_eq!(
                        report
                            .field("failed_turn")
                            .and_then(|number| number.parse::<u64>().ok()),
                        failed_turn,
                        "row {row}: the crash report's turn"
                    );
                }
            }
        }
    });
}

/// An actor that names kinds and whose handler raises a `Kill` on its own
/// actor, by the name it holds, and then fails.
struct Doomed(std::sync::Arc<ActorSystem>, String);

impl Actor for Doomed {
    type Message = Task;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Task) -> &'static str> = Agent::MESSAGE_KIND;

    async fn handle(&mut self, _: Task, _: &mut ActorContext<Self>) -> ActorResult<()> {
        self.0
            .kill(&self.1)
            .await
            .expect("the actor is registered while its handler runs");
        Err(ActorError::user("the handler failed after the Kill"))
    }
}

/// The messages of an actor that watches a peer.
enum Note {
    /// Monitors the peer, waits for its end, so a notice is owed, and stops
    /// its own actor gracefully, so the notice is delivered at the stop.
    Watch(tokio_actors::ActorHandle<Plain>),
    /// As `Watch`, then fails, so the notice is delivered at the stop.
    WatchAndFail(tokio_actors::ActorHandle<Plain>),
    /// Stops its own actor with a failure.
    Quit,
    /// The peer's end; its handler fails.
    Gone,
}

struct Watcher;

impl Watcher {
    async fn watch(ctx: &mut ActorContext<Self>, peer: &tokio_actors::ActorHandle<Plain>) {
        ctx.monitor(peer, |_| Note::Gone).expect("the watcher runs");
        let _ = peer.stop(tokio_actors::StopReason::Graceful).await;
        peer.wait_stopped().await;
    }
}

impl Actor for Watcher {
    type Message = Note;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Note) -> &'static str> = Some(|note| match note {
        Note::Watch(_) => "watch",
        Note::WatchAndFail(_) => "watch_and_fail",
        Note::Quit => "quit",
        Note::Gone => "gone",
    });

    async fn handle(&mut self, note: Note, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        match note {
            Note::Watch(peer) => {
                Self::watch(ctx, &peer).await;
                let _ = ctx.stop(tokio_actors::StopReason::Graceful);
                Ok(())
            }
            Note::WatchAndFail(peer) => {
                Self::watch(ctx, &peer).await;
                Err(ActorError::user("the watching turn failed"))
            }
            Note::Quit => {
                let failure = ActorError::user("the handler stopped its actor");
                let _ = ctx.stop(tokio_actors::StopReason::Failure(failure));
                Ok(())
            }
            Note::Gone => Err(ActorError::user("the notice's handler failed")),
        }
    }
}

/// An actor that names kinds and whose `pre_stop` panics.
struct Stopper;

impl Actor for Stopper {
    type Message = Task;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Task) -> &'static str> = Agent::MESSAGE_KIND;

    async fn handle(&mut self, _: Task, _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }

    async fn pre_stop(&mut self, _: &tokio_actors::StopReason, _: &mut ActorContext<Self>) -> bool {
        panic!("pre_stop panicked")
    }
}

/// An actor that names no kind and whose handler fails.
struct Failing;

impl Actor for Failing {
    type Message = u32;
    type Response = ();

    async fn handle(&mut self, _: u32, _: &mut ActorContext<Self>) -> ActorResult<()> {
        Err(ActorError::user("the handler failed"))
    }
}

/// The messages of the actor whose turns the snapshot table parks.
enum Work {
    Tick,
    Hold,
    Size(usize),
}

/// An actor that names its kinds and parks where the table tells it to:
/// `Hold` waits inside `handle` until the gate opens, `Size` reports a size,
/// and `pre_stop` waits on the gate when the actor was made to.
struct Slow {
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    parked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    park_stop: bool,
}

impl Slow {
    async fn park(&self) {
        self.parked
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.gate
            .acquire()
            .await
            .expect("the gate stays open")
            .forget();
    }
}

impl Actor for Slow {
    type Message = Work;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Work) -> &'static str> = Some(|work| match work {
        Work::Tick => "tick",
        Work::Hold => "hold",
        Work::Size(_) => "size",
    });

    async fn handle(&mut self, work: Work, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        match work {
            Work::Tick => {}
            Work::Hold => self.park().await,
            Work::Size(bytes) => ctx.set_reported_memory(bytes),
        }
        Ok(())
    }

    async fn pre_stop(&mut self, _: &tokio_actors::StopReason, _: &mut ActorContext<Self>) -> bool {
        if self.park_stop {
            self.park().await;
        }
        true
    }
}

/// An actor that names no kind and parks inside `handle`.
struct Mute(
    std::sync::Arc<tokio::sync::Semaphore>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
);

impl Actor for Mute {
    type Message = ();
    type Response = ();

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0
            .acquire()
            .await
            .expect("the gate stays open")
            .forget();
        Ok(())
    }
}

/// A machine that postpones a knock until it is open, and then holds the
/// step that retries the knock until the test lets it go: a handler cannot
/// await, so the turn is held on its thread.
struct Latch {
    parked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    gate: std::sync::mpsc::Receiver<()>,
}

impl StateMachine for Latch {
    type State = Side;
    type Event = Push;
    type Call = ();
    type Reply = ();
    type TimerName = ();

    const EVENT_KIND: Option<fn(&Push) -> &'static str> = Some(|push| match push {
        Push::Knock => "knock",
        Push::Kick => "kick",
        Push::Open => "open",
    });

    fn handle_event(
        &mut self,
        side: &Side,
        event: StatemEvent<Self>,
        cx: &mut StatemContext<'_, Self>,
    ) -> Transition<Side> {
        match (side, event) {
            (Side::Shut, event @ StatemEvent::Cast(Push::Knock)) => {
                assert!(cx.postpone(event).is_ok(), "the knock waits for the latch");
                Transition::Keep
            }
            (Side::Open, StatemEvent::Cast(Push::Knock)) => {
                self.parked
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = self.gate.recv();
                Transition::Keep
            }
            (_, StatemEvent::Cast(Push::Open)) => Transition::Next(Side::Open),
            _ => Transition::Keep,
        }
    }
}

/// What a supervisor's `on_child_stopped` read: the child and whether its
/// event calls it sensitive.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>;

/// A supervisor of two workers, `vault` spawned sensitive and `open` not,
/// that keeps their handles and what each child event said.
struct Boss {
    kids: std::sync::Arc<std::sync::Mutex<Vec<tokio_actors::ActorHandle<Slow>>>>,
    seen: Seen,
}

impl Actor for Boss {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        for (name, sensitive) in [("vault", true), ("open", false)] {
            let mut child = ctx
                .spawn_child(|| Slow {
                    gate: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
                    parked: std::sync::Arc::default(),
                    park_stop: false,
                })
                .named(name)
                .restart_type(tokio_actors::RestartType::Permanent);
            if sensitive {
                child = child.sensitive();
            }
            let handle = child.await?;
            self.kids.lock().unwrap().push(handle);
        }
        Ok(())
    }

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }

    async fn on_child_stopped(
        &mut self,
        event: &tokio_actors::ChildEvent,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        self.seen
            .lock()
            .unwrap()
            .push((event.child_id.as_str().to_string(), event.sensitive));
        Ok(())
    }
}

/// A supervisor that, in one handler, ends its sensitive child, deletes its
/// spec, spawns a child that is not sensitive under the same name and fails:
/// the end of the first child is still owed when the supervisor stops.
struct Swapper {
    seen: Seen,
}

fn swap_child() -> Slow {
    Slow {
        gate: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
        parked: std::sync::Arc::default(),
        park_stop: false,
    }
}

impl Actor for Swapper {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        ctx.spawn_child(swap_child)
            .named("swap")
            .restart_type(tokio_actors::RestartType::Permanent)
            .sensitive()
            .await?;
        Ok(())
    }

    async fn handle(&mut self, (): (), ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        ctx.terminate_child("swap").await?;
        ctx.delete_child("swap")?;
        ctx.spawn_child(swap_child).named("swap").await?;
        Err(ActorError::user("the supervisor fails"))
    }

    async fn on_child_stopped(
        &mut self,
        event: &tokio_actors::ChildEvent,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        self.seen
            .lock()
            .unwrap()
            .push((event.child_id.as_str().to_string(), event.sensitive));
        Ok(())
    }
}

/// Waits for `cond`, looking again every few milliseconds.
async fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A snapshot row reads an actor from outside, without asking it. While
/// turns are timed it names the kind of the `handle` turn in flight, and
/// only of that turn: a hook that is not `handle`, an idle actor and an actor
/// that names no kind read none, and the stuck-turn report names the same
/// kind. While turn tracking is on the row counts the callbacks begun and
/// sums the time of those that ended; under a threshold alone it does
/// neither, and a state machine's step names the event it took from the
/// machine's own queue. The size an actor reports for itself needs no switch.
/// A supervisor's child callbacks are counted like any callback. Every row
/// and every event says whether its actor is sensitive, the child of a
/// supervisor's event included, and a sensitive actor accepts the fault of a
/// stop with a failure and is restarted. The bit of a child's end is the bit
/// of that incarnation, also when its spec was deleted and another child
/// took its name before the end was reported.
#[test]
fn a_row_reads_the_turn_in_flight() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::Arc;
    use tokio_actors::telemetry::ActorRecord;
    use tokio_actors::{ActorConfig, StopReason, SupervisionAction, SupervisionConfig};

    common::run(2, async {
        let system = ActorSystem::create(format!("message-kind-rows-{}", uuid::Uuid::new_v4()))
            .expect("a fresh system name");
        let row_of = |name: &str| -> Option<ActorRecord> {
            system
                .snapshot()
                .into_iter()
                .find(|row| row.name.as_deref() == Some(name))
        };
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let parked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, mut stuck) = unbounded_channel();
        assert!(system.attach_telemetry(
            "stuck",
            KindSet::of(&[EventKind::TurnStuck]),
            move |event| {
                if let TelemetryEvent::TurnStuck { actor, message, .. } = event {
                    let _ = tx.send((actor.id().clone(), *message));
                }
            }
        ));
        let hold = system.hold_turn_tracking();
        system.set_turn_warning_threshold(Some(Duration::from_millis(20)));

        // Idle after counted turns: the two start hooks and two messages.
        let slow = Slow {
            gate: gate.clone(),
            parked: parked.clone(),
            park_stop: true,
        }
        .spawn()
        .named("slow")
        .on_system(&system)
        .await
        .unwrap();
        assert_eq!(row_of("slow").unwrap().reported_memory, None);
        slow.send(Work::Tick).await.unwrap();
        slow.send(Work::Size(4096)).await.unwrap();
        let idle = row_of("slow").unwrap();
        assert_eq!((idle.in_turn, idle.turn_message), (None, None), "idle");
        assert_eq!(idle.turns, Some(4), "idle: the callbacks begun");
        assert_eq!(idle.reported_memory, Some(4096));
        assert!(!idle.actor.sensitive());

        // Parked in `handle`: the row and the stuck report name the kind.
        slow.notify(Work::Hold).await.unwrap();
        until("the turn to park", || parked.load(SeqCst) == 1).await;
        let since = std::time::Instant::now();
        let held = row_of("slow").unwrap();
        assert!(held.in_turn.is_some(), "parked in handle: in a turn");
        assert_eq!(held.turn_message, Some("hold"), "parked in handle");
        assert_eq!(held.turns, Some(5), "the turn in flight is counted");
        let busy_before = held.busy.expect("the time of the turns that ended");
        let named = loop {
            let (id, message) = tokio::time::timeout(Duration::from_secs(60), stuck.recv())
                .await
                .expect("the stuck report within the bound")
                .expect("the sink stays attached");
            if &id == slow.id() {
                break message;
            }
        };
        assert_eq!(
            named,
            Some("hold"),
            "the stuck report names the turn's kind"
        );
        // The turn ends: its length joins the busy time, once.
        let waited = since.elapsed();
        gate.add_permits(1);
        until("the turn's time to be counted", || {
            row_of("slow").is_some_and(|row| {
                row.in_turn.is_none() && row.busy.is_some_and(|busy| busy >= busy_before + waited)
            })
        })
        .await;

        // Parked in a hook that is not `handle`, right after a `handle`
        // turn: in a turn, with no kind.
        let _ = slow.stop(StopReason::Graceful).await;
        until("pre_stop to park", || parked.load(SeqCst) == 2).await;
        let stopping = row_of("slow").unwrap();
        assert!(stopping.in_turn.is_some(), "parked in pre_stop: in a turn");
        assert_eq!(stopping.turn_message, None, "a hook names no message");
        gate.add_permits(1);
        slow.wait_stopped().await;

        // An actor that names no kind, parked in `handle`.
        let mute = Mute(gate.clone(), parked.clone())
            .spawn()
            .named("mute")
            .on_system(&system)
            .await
            .unwrap();
        mute.notify(()).await.unwrap();
        until("the mute turn to park", || parked.load(SeqCst) == 3).await;
        let row = row_of("mute").unwrap();
        assert!(row.in_turn.is_some());
        assert_eq!((row.turn_message, row.turns), (None, Some(3)), "names none");

        // A state machine's engine step: the row names the event the step
        // took from the machine's own queue, as the turn's event does. A
        // handler cannot await, so the step holds its thread: the look is
        // made from a plain thread, which then lets the step go, so the row
        // is read while the turn runs on a runtime of either flavor.
        let (open_latch, latch_gate) = std::sync::mpsc::channel();
        let (looked, row) = tokio::sync::oneshot::channel();
        let looker = {
            let system = system.clone();
            let parked = parked.clone();
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                while parked.load(SeqCst) < 4 && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let row = system
                    .snapshot()
                    .into_iter()
                    .find(|row| row.name.as_deref() == Some("latch"));
                let _ = open_latch.send(());
                let _ = looked.send(row);
            })
        };
        let latch = StatemActor::new(
            Latch {
                parked: parked.clone(),
                gate: latch_gate,
            },
            Side::Shut,
        )
        .spawn()
        .named("latch")
        .on_system(&system)
        .await
        .unwrap();
        latch.cast(Push::Knock).await.unwrap();
        latch.cast(Push::Open).await.unwrap();
        let row = row
            .await
            .expect("the looker reports")
            .expect("the latch's row");
        looker.join().expect("the looker ends");
        assert!(row.in_turn.is_some(), "the step is a turn in flight");
        assert_eq!(row.turn_message, Some("knock"), "a step names its event");

        // A threshold without tracking: the turn in flight and its kind, no
        // count and no busy time.
        drop(hold);
        assert!(!system.turn_tracking(), "the last hold is gone");
        let late = Slow {
            gate: gate.clone(),
            parked: parked.clone(),
            park_stop: false,
        }
        .spawn()
        .named("late")
        .on_system(&system)
        .await
        .unwrap();
        late.notify(Work::Hold).await.unwrap();
        until("the late turn to park", || parked.load(SeqCst) == 5).await;
        let row = row_of("late").unwrap();
        assert!(row.in_turn.is_some(), "timed by the threshold");
        assert_eq!(row.turn_message, Some("hold"), "timed by the threshold");
        assert_eq!((row.turns, row.busy), (None, None), "not counted");
        // A reported size needs no switch.
        gate.add_permits(2);
        late.send(Work::Size(7)).await.unwrap();
        assert_eq!(row_of("late").unwrap().reported_memory, Some(7));
        system.set_turn_warning_threshold(None);

        // Sensitive: rows, the supervisor's own view, and the events of a
        // fault that reads no state.
        let (tx, mut ends) = unbounded_channel();
        assert!(system.attach_telemetry(
            "ends",
            KindSet::of(&[EventKind::ActorEnded, EventKind::ChildDied]),
            move |event| match event {
                TelemetryEvent::ActorEnded {
                    actor,
                    last_message,
                    ..
                } => {
                    let named = last_message.is_some();
                    let _ = tx.send(("ended", actor.id().clone(), actor.sensitive(), named));
                }
                TelemetryEvent::ChildDied {
                    child, decision, ..
                } => {
                    let restarted = *decision == SupervisionAction::RestartInitiated;
                    let _ = tx.send(("died", child.id().clone(), child.sensitive(), restarted));
                }
                _ => {}
            }
        ));
        let counted = system.hold_turn_tracking();
        let kids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen: Seen = Arc::default();
        let boss = Boss {
            kids: kids.clone(),
            seen: seen.clone(),
        }
        .spawn()
        .named("boss")
        .with_config(ActorConfig::default().with_supervision(SupervisionConfig::one_for_one()))
        .on_system(&system)
        .await
        .unwrap();
        let (vault, open) = {
            let kids = kids.lock().unwrap();
            (kids[0].clone(), kids[1].clone())
        };
        let before = row_of("vault").unwrap();
        assert!(before.actor.sensitive(), "the sensitive child's row");
        assert!(!row_of("open").unwrap().actor.sensitive());
        assert!(!row_of("boss").unwrap().actor.sensitive());
        let children = tokio_actors::SupervisorRef::of(&boss)
            .which_children()
            .await
            .unwrap();
        let marks: Vec<(String, bool)> = children
            .iter()
            .map(|child| (child.id.as_str().to_string(), child.sensitive))
            .collect();
        assert_eq!(
            marks,
            [("vault".to_string(), true), ("open".to_string(), false)]
        );
        for (child, sensitive) in [(&vault, true), (&open, false)] {
            child
                .stop(StopReason::Failure(ActorError::user("a fault")))
                .await
                .expect("a stop with a failure is accepted");
            let name = child.id().as_str().to_string();
            let mut got = Vec::new();
            while got.len() < 2 {
                let (what, id, marked, flag) =
                    tokio::time::timeout(Duration::from_secs(60), ends.recv())
                        .await
                        .expect("the end within the bound")
                        .expect("the sink stays attached");
                if id.as_str() == name {
                    got.push((what, marked, flag));
                }
            }
            got.sort_unstable();
            // The child's death is restarted, and a stop names no message.
            assert_eq!(
                got,
                [("died", sensitive, true), ("ended", sensitive, false)],
                "{name}"
            );
        }
        until("the supervisor's two callbacks", || {
            seen.lock().unwrap().len() == 2
        })
        .await;
        assert_eq!(
            *seen.lock().unwrap(),
            [("vault".to_string(), true), ("open".to_string(), false)]
        );
        // The supervisor's two start hooks and its two child callbacks.
        assert_eq!(row_of("boss").unwrap().turns, Some(4), "callbacks counted");
        drop(counted);
        until("the sensitive child to run again", || {
            row_of("vault").is_some_and(|row| {
                row.actor.incarnation() != before.actor.incarnation() && row.actor.sensitive()
            })
        })
        .await;
        let _ = boss.stop(StopReason::Graceful).await;
        boss.wait_stopped().await;

        // The end of a sensitive child is owed when its supervisor stops, and
        // by then another child, not sensitive, holds its name: the end is
        // reported with the bit of the child that ended.
        let swapped: Seen = Arc::default();
        let swapper = Swapper {
            seen: swapped.clone(),
        }
        .spawn()
        .named("swapper")
        .with_config(ActorConfig::default().with_supervision(SupervisionConfig::one_for_one()))
        .on_system(&system)
        .await
        .unwrap();
        assert!(swapper.send(()).await.is_err(), "the supervisor fails");
        swapper.wait_stopped().await;
        assert!(
            swapped
                .lock()
                .unwrap()
                .contains(&("swap".to_string(), true)),
            "the first child's event keeps its bit: {:?}",
            swapped.lock().unwrap()
        );
        loop {
            let (what, id, marked, _) = tokio::time::timeout(Duration::from_secs(60), ends.recv())
                .await
                .expect("the first child's death within the bound")
                .expect("the sink stays attached");
            if what == "died" && id.as_str() == "swap" && marked {
                break;
            }
        }
        let _ = (mute, late, latch);
    });
}
