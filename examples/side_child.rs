//! A side child beside a worker. A supervisor starts its worker when it
//! starts. Later a second child is started beside the worker through the
//! `SupervisorRef`: the supervisor serves the request between two of its
//! turns, and the call returns once that child's first start is over. The
//! two share the supervisor's restart budget and not each other's fate:
//! under `one_for_one` a failure of the side child restarts it alone. A
//! stopping supervisor ends its children newest first, one at a time, so the
//! side child, started after the worker, ends before it. Marked significant
//! under an auto shutdown, its normal end would end the tree as well: the
//! `supervisor_ref` example shows that part.

use std::time::Duration;

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{
    ActorError, ActorResult, ActorSystem, RestartType, StopReason, SupervisionConfig, SupervisorRef,
};

const WAIT: Duration = Duration::from_secs(20);
const WORKER: &str = "side-child-worker";
const SIDE: &str = "side-child-worker.side";

type Events = UnboundedSender<String>;

struct Worker {
    total: u32,
    events: Events,
}

impl Actor for Worker {
    type Message = u32;
    type Response = u32;

    async fn on_started(&mut self, _: &mut ActorContext<Self>) -> ActorResult<()> {
        let _ = self.events.send("worker started".into());
        Ok(())
    }

    async fn handle(&mut self, add: u32, _: &mut ActorContext<Self>) -> ActorResult<u32> {
        self.total += add;
        Ok(self.total)
    }

    async fn on_stopped(
        &mut self,
        reason: &StopReason,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        let _ = self.events.send(format!("worker stopped ({reason})"));
        Ok(())
    }
}

/// The side child. Any message makes its turn fail.
struct Side {
    events: Events,
}

impl Actor for Side {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, _: &mut ActorContext<Self>) -> ActorResult<()> {
        let _ = self.events.send("side child started".into());
        Ok(())
    }

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        Err(ActorError::user("the side child failed"))
    }

    async fn on_stopped(
        &mut self,
        reason: &StopReason,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        let _ = self.events.send(format!("side child stopped ({reason})"));
        Ok(())
    }
}

struct Top {
    events: Events,
}

impl Actor for Top {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        let events = self.events.clone();
        ctx.spawn_child(move || Worker {
            total: 0,
            events: events.clone(),
        })
        .named(WORKER)
        .await_init()
        .await?;
        Ok(())
    }

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }
}

/// Prints the next `count` reports of the children, in the order they came.
async fn print_next(
    seen: &mut UnboundedReceiver<String>,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..count {
        let line = timeout(WAIT, seen.recv()).await?;
        println!("{}", line.ok_or("every child ended")?);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let system = ActorSystem::create("side-child-example")?;
    let (events, mut seen) = mpsc::unbounded_channel();
    let top = Top {
        events: events.clone(),
    }
    .spawn()
    .on_system(&system)
    .named("side-child-top")
    .with_supervision(SupervisionConfig::one_for_one())
    .await?;
    print_next(&mut seen, 1).await?;

    // The side child: a failure restarts it, a normal end does not.
    let side = SupervisorRef::of(&top)
        .start_child(
            move || Side {
                events: events.clone(),
            },
            |child| {
                child
                    .named(SIDE)
                    .restart_type(RestartType::Transient)
                    .await_init()
            },
        )
        .await?;
    print_next(&mut seen, 1).await?;

    let worker = system
        .get::<Worker>(WORKER)
        .ok_or("the worker is not registered")?;
    worker.send(7).await?;

    // The failed turn ends the side child, and the supervisor restarts it
    // alone: the worker keeps the total it had.
    println!(
        "the side child's turn failed: {}",
        side.send(()).await.is_err()
    );
    print_next(&mut seen, 2).await?;
    println!("the worker's total is still {}", worker.send(0).await?);

    top.stop(StopReason::Graceful).await?;
    timeout(WAIT, top.wait_stopped()).await?;
    print_next(&mut seen, 2).await?;
    Ok(())
}
