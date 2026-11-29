//! A load reader: it holds turn tracking, looks at the system snapshot and
//! prints each actor's row. The snapshot asks no actor anything, so the row
//! of an actor that is busy inside a long turn is read all the same: how many
//! callbacks it has begun, how long they ran, how long the turn in flight has
//! run and which message that turn handles, and the size the actor reported
//! for itself.

use std::sync::Arc;

use tokio::sync::Notify;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorResult, ActorSystem, StopReason};

enum Step {
    Add(String),
    Rebuild,
}

/// An index that keeps documents and rebuilds itself in one long turn.
struct Indexer {
    documents: Vec<String>,
    rebuilding: Arc<Notify>,
    finish: Arc<Notify>,
}

impl Actor for Indexer {
    type Message = Step;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Step) -> &'static str> = Some(|step| match step {
        Step::Add(_) => "add",
        Step::Rebuild => "rebuild",
    });

    async fn handle(&mut self, step: Step, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        match step {
            Step::Add(document) => {
                self.documents.push(document);
                // The actor's own figure of what it holds: the crate measures
                // nothing, and shows the last value reported.
                ctx.set_reported_memory(self.documents.iter().map(String::len).sum());
            }
            Step::Rebuild => {
                self.rebuilding.notify_one();
                self.finish.notified().await;
            }
        }
        Ok(())
    }
}

fn print_rows(system: &ActorSystem) {
    for row in system.snapshot() {
        println!(
            "{}: {:?}, mailbox {}/{}, turns {:?}, busy {:?}, in turn {:?} handling {:?}, reports {:?} bytes",
            row.name.as_deref().unwrap_or("(unnamed)"),
            row.status,
            row.mailbox_len,
            row.mailbox_capacity,
            row.turns,
            row.busy,
            row.in_turn,
            row.turn_message,
            row.reported_memory,
        );
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let system = ActorSystem::create("actor-load-example")?;
    // Turns are counted and timed while turn tracking is on. The hold keeps
    // it on until it is dropped, whatever another reader does; an application
    // that owns the system may switch it with `set_turn_tracking(true)`.
    let tracking = system.hold_turn_tracking();

    let rebuilding = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let indexer = Indexer {
        documents: Vec::new(),
        rebuilding: rebuilding.clone(),
        finish: finish.clone(),
    }
    .spawn()
    .named("indexer")
    .on_system(&system)
    .await?;

    for document in ["actors", "mailboxes", "supervisors"] {
        indexer.send(Step::Add(document.to_string())).await?;
    }
    println!("between turns:");
    print_rows(&system);

    // The rebuild is one long turn, with two more messages waiting behind it.
    indexer.notify(Step::Rebuild).await?;
    rebuilding.notified().await;
    indexer.notify(Step::Add("timers".to_string())).await?;
    indexer.notify(Step::Add("links".to_string())).await?;
    println!("inside the rebuild:");
    print_rows(&system);

    finish.notify_one();
    indexer.stop(StopReason::Graceful).await?;
    indexer.wait_stopped().await;
    drop(tracking);
    println!("turn tracking on: {}", system.turn_tracking());
    Ok(())
}
