//! Blocking work inside a handler. The owner of the data hands a blocking
//! read to the runtime's blocking pool with `spawn_blocking` and awaits it in
//! its own `handle`: no worker thread is held while the read runs, and the
//! actor still takes one message at a time, so the result lands in its own
//! state with no lock.

use std::path::PathBuf;

use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorError, ActorResult, StopReason};

enum Msg {
    Load(PathBuf),
    Longest,
}

/// Keeps the lines of the file it last loaded.
struct Archive {
    lines: Vec<String>,
}

impl Actor for Archive {
    type Message = Msg;
    type Response = String;

    async fn handle(&mut self, msg: Msg, _: &mut ActorContext<Self>) -> ActorResult<String> {
        match msg {
            Msg::Load(path) => {
                // `std::fs` blocks its thread: it runs on the blocking pool,
                // and this turn waits for it without holding a worker.
                let text = tokio::task::spawn_blocking(move || std::fs::read_to_string(path))
                    .await
                    .map_err(|join| ActorError::user(format!("the read did not finish: {join}")))?
                    .map_err(|io| ActorError::user(format!("the read failed: {io}")))?;
                self.lines = text.lines().map(str::to_string).collect();
                Ok(format!("{} lines", self.lines.len()))
            }
            Msg::Longest => Ok(self
                .lines
                .iter()
                .max_by_key(|line| line.len())
                .cloned()
                .unwrap_or_default()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("blocking-work-{}.txt", std::process::id()));
    std::fs::write(&path, "actors\nmailboxes and their bounds\nlinks\n")?;

    let archive = Archive { lines: Vec::new() }
        .spawn()
        .named("archive")
        .await?;
    println!("loaded {}", archive.send(Msg::Load(path.clone())).await?);
    println!("longest line: {}", archive.send(Msg::Longest).await?);

    archive.stop(StopReason::Graceful).await?;
    archive.wait_stopped().await;
    std::fs::remove_file(&path)?;
    Ok(())
}
