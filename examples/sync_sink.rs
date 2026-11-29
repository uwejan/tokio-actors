//! A sink for code that is not an actor: a callback on a plain thread hands
//! each event to an actor with `try_notify`, which never waits, and counts
//! the events a full mailbox refuses, so a loss is a number and never a
//! silence.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorConfig, ActorHandle, ActorResult, StopReason, TrySendError};

enum Record {
    Event(u64),
    Count,
}

/// Collects events. Its first event waits until it is let go, so the example
/// can fill its mailbox.
struct Collector {
    seen: u64,
    highest: u64,
    busy: Arc<Notify>,
    go: Arc<Notify>,
}

impl Actor for Collector {
    type Message = Record;
    type Response = (u64, u64);

    async fn handle(
        &mut self,
        record: Record,
        _: &mut ActorContext<Self>,
    ) -> ActorResult<(u64, u64)> {
        if let Record::Event(number) = record {
            self.seen += 1;
            self.highest = self.highest.max(number);
            if self.seen == 1 {
                self.busy.notify_one();
                self.go.notified().await;
            }
        }
        Ok((self.seen, self.highest))
    }
}

/// What the sync code keeps: the collector's handle and the count of the
/// events it could not hand over.
#[derive(Clone)]
struct Sink {
    collector: ActorHandle<Collector>,
    refused: Arc<AtomicU64>,
}

impl Sink {
    /// Hands one event over. It never waits and never fails its caller: an
    /// event the mailbox has no room for, or an ended collector, is counted.
    fn emit(&self, event: u64) {
        match self.collector.try_notify(Record::Event(event)) {
            Ok(()) => {}
            Err(TrySendError::Full | TrySendError::Closed) => {
                self.refused.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let busy = Arc::new(Notify::new());
    let go = Arc::new(Notify::new());
    let collector = Collector {
        seen: 0,
        highest: 0,
        busy: busy.clone(),
        go: go.clone(),
    }
    .spawn()
    .named("collector")
    .with_config(ActorConfig::default().with_mailbox_capacity(8))
    .await?;
    let sink = Sink {
        collector: collector.clone(),
        refused: Arc::new(AtomicU64::new(0)),
    };

    // The collector is inside its first turn: nothing leaves its mailbox.
    sink.emit(0);
    busy.notified().await;

    // A burst from a plain thread: eight events fit, the rest are refused.
    let burst = sink.clone();
    std::thread::spawn(move || {
        for event in 1..=20 {
            burst.emit(event);
        }
    })
    .join()
    .expect("the burst thread ends");

    go.notify_one();
    let (seen, highest) = collector.send(Record::Count).await?;
    println!(
        "collected {seen} events up to number {highest}, refused {}",
        sink.refused.load(Ordering::Relaxed)
    );

    collector.stop(StopReason::Graceful).await?;
    collector.wait_stopped().await;
    Ok(())
}
