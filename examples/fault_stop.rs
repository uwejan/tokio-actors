//! A fault planted from outside. A test that needs a worker to end abnormally
//! asks for it on the worker's handle: `stop` with a `Failure` reason ends the
//! incarnation with that failure, and `ActorError::Panic` gives the end the
//! class of a panic. The stop reads none of the worker's state, so a sensitive
//! worker accepts it. Its supervisor sees the end as any other failure and
//! restarts the worker, and what the incarnation held ends with it.

use std::time::Duration;

use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::time::timeout;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{
    ActorError, ActorResult, ActorSystem, ChildEvent, StopReason, SupervisionConfig,
};

const WAIT: Duration = Duration::from_secs(20);
const WORKER: &str = "fault-stop-worker";

/// The class of an end, without the failure's text.
fn class(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Failure(ActorError::Panic(_)) => "a failure of the panic class",
        StopReason::Failure(_) => "a failure",
        _ => "no failure",
    }
}

/// A counter that reports each start of one of its incarnations.
struct Worker {
    count: u32,
    started: UnboundedSender<()>,
}

impl Actor for Worker {
    type Message = u32;
    type Response = u32;

    // A sensitive actor refuses the `sys()` calls that read or change its
    // state. The stop below reads no state, so it ends this worker all the
    // same.
    const SENSITIVE: bool = true;

    async fn on_started(&mut self, _: &mut ActorContext<Self>) -> ActorResult<()> {
        let _ = self.started.send(());
        Ok(())
    }

    async fn handle(&mut self, add: u32, _: &mut ActorContext<Self>) -> ActorResult<u32> {
        self.count += add;
        Ok(self.count)
    }

    // `pre_stop` is not asked about a failure, and this hook runs.
    async fn on_stopped(
        &mut self,
        reason: &StopReason,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        println!("worker stopped holding {}: {}", self.count, class(reason));
        Ok(())
    }
}

struct Top {
    started: UnboundedSender<()>,
    seen: UnboundedSender<String>,
}

impl Actor for Top {
    type Message = ();
    type Response = ();

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        let started = self.started.clone();
        ctx.spawn_child(move || Worker {
            count: 0,
            started: started.clone(),
        })
        .named(WORKER)
        .await?;
        Ok(())
    }

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<()> {
        Ok(())
    }

    // The text of a failure is the child's own, so a supervisor that prints
    // or stores a reason reads the sensitive bit first. The class and the
    // action say nothing of the child's data.
    async fn on_child_stopped(
        &mut self,
        event: &ChildEvent,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<()> {
        let child = if event.sensitive {
            "a sensitive child"
        } else {
            "a child"
        };
        let _ = self.seen.send(format!(
            "supervisor: {child} ended with {}, {:?}",
            class(&event.reason),
            event.action
        ));
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let system = ActorSystem::create("fault-stop-example")?;
    let (started, mut starts) = mpsc::unbounded_channel();
    let (seen, mut ends) = mpsc::unbounded_channel();
    let top = Top { started, seen }
        .spawn()
        .on_system(&system)
        .named("fault-stop-top")
        .with_supervision(SupervisionConfig::one_for_one())
        .await?;

    timeout(WAIT, starts.recv()).await?;
    let first = system
        .get::<Worker>(WORKER)
        .ok_or("the first incarnation is not registered")?;
    println!("the first incarnation counts {}", first.send(5).await?);

    // The planted fault. It is a request on the worker's stop lane: taken at
    // the next turn boundary, ahead of the messages queued behind it.
    first
        .stop(StopReason::Failure(ActorError::Panic(
            "planted by the test".into(),
        )))
        .await?;
    let reason = timeout(WAIT, first.wait_stopped()).await?;
    println!("the handle reads {}", class(&reason));
    let line = timeout(WAIT, ends.recv()).await?;
    println!("{}", line.ok_or("the supervisor ended early")?);

    // The restart is over when the next incarnation has started, and the
    // name finds it. Its count starts again.
    timeout(WAIT, starts.recv()).await?;
    let second = system
        .get::<Worker>(WORKER)
        .ok_or("the second incarnation is not registered")?;
    println!("the second incarnation counts {}", second.send(1).await?);

    top.stop(StopReason::Graceful).await?;
    timeout(WAIT, top.wait_stopped()).await?;
    Ok(())
}
