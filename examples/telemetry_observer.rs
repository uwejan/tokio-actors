//! An observer actor: it subscribes from its own context to the ends of every
//! actor of the system, keeps the ones under one supervisor and reports each.
//! For a worker whose `handle` turn failed it names the message the turn
//! handled and the turn's number; for every end it says which supervisors
//! the actor ran under, and it shows no reason of an actor that is sensitive.

use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::time::timeout;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::telemetry::{Delivery, EventKind, Filter, KindSet, Scope, TelemetryEvent};
use tokio_actors::{
    ActorConfig, ActorError, ActorHandle, ActorId, ActorResult, ActorSystem, RestartType,
    StopReason, SupervisionConfig,
};

/// How long the example waits for any one report before it gives up.
const BOUND: Duration = Duration::from_secs(20);

enum Job {
    Fetch,
    Parse,
}

/// A worker that names the kind of each message it takes: a static name,
/// never the message's contents.
struct Worker;

impl Actor for Worker {
    type Message = Job;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Job) -> &'static str> = Some(|job| match job {
        Job::Fetch => "fetch",
        Job::Parse => "parse",
    });

    async fn handle(&mut self, job: Job, _: &mut ActorContext<Self>) -> ActorResult<()> {
        match job {
            Job::Fetch => Ok(()),
            Job::Parse => Err(ActorError::user("a line the parser cannot read")),
        }
    }
}

/// The supervisor of two workers: `reader`, and `vault`, which is spawned
/// sensitive.
struct Pool {
    workers: UnboundedSender<ActorHandle<Worker>>,
}

impl Actor for Pool {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        let reader = ctx
            .spawn_child(|| Worker)
            .named("reader")
            .restart_type(RestartType::Permanent)
            .await?;
        let vault = ctx
            .spawn_child(|| Worker)
            .named("vault")
            .restart_type(RestartType::Permanent)
            .sensitive()
            .await?;
        let _ = self.workers.send(reader);
        let _ = self.workers.send(vault);
        Ok(())
    }

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }
}

/// An event of the subtree, as the observer's own message.
struct Seen(Delivery);

/// The observer. Its subscription belongs to this incarnation: it ends when
/// the observer stops, and a restarted observer subscribes again.
struct Observer {
    root: ActorId,
    reports: UnboundedSender<String>,
}

impl Actor for Observer {
    type Message = Seen;
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        // A subscription of the whole system, narrowed to two kinds. The map
        // turns each delivery into a message of this actor's own.
        let ends = KindSet::of(&[EventKind::ActorEnded, EventKind::ChildDied]);
        ctx.subscribe(Filter::new(Scope::System).kinds(ends), Seen);
        Ok(())
    }

    async fn handle(&mut self, seen: Seen, _: &mut ActorContext<Self>) -> ActorResult<()> {
        // Each event names its actor with the supervisors above it, so the
        // observer keeps the actors under its root without reading a name.
        // `Scope::Subtree(root)` in the filter makes the same cut.
        let under_root = seen
            .0
            .event
            .subject()
            .is_some_and(|actor| actor.is_descendant_of(&self.root));
        if !under_root {
            return Ok(());
        }
        let report = match &*seen.0.event {
            TelemetryEvent::ActorEnded {
                actor,
                reason,
                last_message,
                failed_turn,
                ..
            } => {
                // The supervisors above the actor, parent first.
                let under: Vec<&str> = actor.ancestors().map(|(id, _)| id.as_str()).collect();
                // An event carries the full reason of every actor: the reader
                // decides what to show, and asks the event whose reason it is.
                let why = if actor.sensitive() {
                    "a reason that is not shown".to_string()
                } else {
                    reason.to_string()
                };
                let turn = match (last_message, failed_turn) {
                    (Some(kind), Some(turn)) => {
                        format!(" while handling `{kind}`, its turn {turn}")
                    }
                    (Some(kind), None) => format!(" while handling `{kind}`"),
                    _ => String::new(),
                };
                format!("{} under {under:?} ended{turn}: {why}", actor.id())
            }
            TelemetryEvent::ChildDied {
                child, decision, ..
            } => format!(
                "{} died (sensitive: {}); its supervisor decided {decision:?}",
                child.id(),
                child.sensitive()
            ),
            _ => return Ok(()),
        };
        let _ = self.reports.send(report);
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let system = ActorSystem::create("telemetry-observer-example")?;
    // The number of a failed turn is counted while turn tracking is on. A
    // reader that needs the switch holds it, and releases it by dropping the
    // hold, so it never switches tracking off under another reader.
    let _tracking = system.hold_turn_tracking();

    let (workers, mut spawned) = unbounded_channel();
    let pool = Pool { workers }
        .spawn()
        .named("pool")
        .with_config(ActorConfig::default().with_supervision(SupervisionConfig::one_for_one()))
        .on_system(&system)
        .await?;
    let reader = spawned.recv().await.expect("the pool spawns the reader");
    let vault = spawned.recv().await.expect("the pool spawns the vault");

    let (reports, mut reported) = unbounded_channel();
    let observer = Observer {
        root: pool.id().clone(),
        reports,
    }
    .spawn()
    .named("observer")
    .on_system(&system)
    .await?;

    // The reader fails inside a `handle` turn: its end names the message and
    // the turn, and its supervisor restarts it.
    reader.send(Job::Fetch).await?;
    let _ = reader.send(Job::Parse).await;
    for _ in 0..2 {
        let report = timeout(BOUND, reported.recv()).await?;
        println!("{}", report.expect("the observer reports"));
    }

    // The vault is faulted from outside with a stop that carries a failure.
    // The stop reads no state, so a sensitive actor accepts it, and since no
    // turn failed the end names no message.
    vault
        .stop(StopReason::Failure(ActorError::user("a secret went wrong")))
        .await?;
    for _ in 0..2 {
        let report = timeout(BOUND, reported.recv()).await?;
        println!("{}", report.expect("the observer reports"));
    }

    pool.stop(StopReason::Graceful).await?;
    pool.wait_stopped().await;
    observer.stop(StopReason::Graceful).await?;
    observer.wait_stopped().await;
    Ok(())
}
