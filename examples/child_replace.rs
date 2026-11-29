//! Replacing a child under the same name. A supervisor keeps a child's spec
//! while the child is down, so a new child under that name is refused until
//! the spec is deleted: the supervisor ends the child with `terminate_child`,
//! removes its spec with `delete_child`, and then spawns the replacement.

use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorConfig, ActorHandle, ActorResult, StopReason, SupervisionConfig};

/// A worker that answers with the version it was built with.
struct Worker {
    version: u32,
}

impl Actor for Worker {
    type Message = ();
    type Response = u32;

    async fn handle(&mut self, (): (), _: &mut ActorContext<Self>) -> ActorResult<u32> {
        Ok(self.version)
    }
}

enum Order {
    Current,
    Replace(u32),
}

struct Supervisor {
    worker: Option<ActorHandle<Worker>>,
}

impl Actor for Supervisor {
    type Message = Order;
    type Response = ActorHandle<Worker>;

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        let worker = ctx
            .spawn_child(|| Worker { version: 1 })
            .named("worker")
            .await?;
        self.worker = Some(worker);
        Ok(())
    }

    async fn handle(
        &mut self,
        order: Order,
        ctx: &mut ActorContext<Self>,
    ) -> ActorResult<ActorHandle<Worker>> {
        if let Order::Replace(version) = order {
            // The name is taken while the spec is held, whether the child
            // runs or not.
            let refused = ctx
                .spawn_child(move || Worker { version })
                .named("worker")
                .await;
            println!(
                "a second child under the name: {}",
                refused
                    .err()
                    .map_or("spawned".to_string(), |err| err.to_string())
            );

            ctx.terminate_child("worker").await?;
            ctx.delete_child("worker")?;
            let worker = ctx
                .spawn_child(move || Worker { version })
                .named("worker")
                .await?;
            self.worker = Some(worker);
        }
        Ok(self
            .worker
            .clone()
            .expect("the worker was spawned at the start"))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let supervisor = Supervisor { worker: None }
        .spawn()
        .named("supervisor")
        .with_config(ActorConfig::default().with_supervision(SupervisionConfig::one_for_one()))
        .await?;

    let first = supervisor.send(Order::Current).await?;
    println!("worker version {}", first.send(()).await?);

    let second = supervisor.send(Order::Replace(2)).await?;
    println!("worker version {}", second.send(()).await?);
    println!(
        "the first worker still answers: {}",
        first.send(()).await.is_ok()
    );

    supervisor.stop(StopReason::Graceful).await?;
    supervisor.wait_stopped().await;
    Ok(())
}
