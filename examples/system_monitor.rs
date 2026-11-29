//! The system monitor: one actor is told when a turn runs long, with the
//! kind of the message that turn handles, and when a mailbox grows long and
//! when it shrinks again. A system has one monitor: while its holder lives,
//! another actor that asks for it is refused, so a library and an
//! application on one system never take it from each other.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::telemetry::{Delivery, LongQueue, MonitorConfig, MonitorError, TelemetryEvent};
use tokio_actors::{ActorResult, ActorSystem, StopReason};

/// How long the example waits for any one report before it gives up.
const BOUND: Duration = Duration::from_secs(20);

/// The monitor: each report arrives in its mailbox as a message.
struct Watch {
    reports: UnboundedSender<String>,
}

impl Actor for Watch {
    type Message = Delivery;
    type Response = ();

    async fn handle(&mut self, told: Delivery, _: &mut ActorContext<Self>) -> ActorResult<()> {
        let report = match &*told.event {
            TelemetryEvent::TurnStuck {
                actor,
                elapsed,
                threshold,
                message,
            } => format!(
                "{} has been in one turn for {elapsed:?} (over {threshold:?}), handling {message:?}",
                actor.id()
            ),
            TelemetryEvent::MailboxBacklog {
                actor,
                entered,
                len,
                capacity,
            } => format!(
                "{}'s mailbox {} at {len} of {capacity}",
                actor.id(),
                if *entered { "is long" } else { "is short again" }
            ),
            _ => return Ok(()),
        };
        let _ = self.reports.send(report);
        Ok(())
    }
}

enum Order {
    Report,
    Note,
}

/// A worker whose `Report` runs until it is told to finish.
struct Clerk {
    writing: Arc<Notify>,
    finish: Arc<Notify>,
}

impl Actor for Clerk {
    type Message = Order;
    type Response = ();

    const MESSAGE_KIND: Option<fn(&Order) -> &'static str> = Some(|order| match order {
        Order::Report => "report",
        Order::Note => "note",
    });

    async fn handle(&mut self, order: Order, _: &mut ActorContext<Self>) -> ActorResult<()> {
        if matches!(order, Order::Report) {
            self.writing.notify_one();
            self.finish.notified().await;
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let system = ActorSystem::create("system-monitor-example")?;
    let (reports, mut reported) = unbounded_channel();
    let watch = Watch { reports }
        .spawn()
        .named("watch")
        .on_system(&system)
        .await?;
    let config = MonitorConfig {
        long_schedule: Some(Duration::from_millis(50)),
        long_message_queue: Some(LongQueue {
            enable: 3,
            disable: 1,
        }),
    };
    system.system_monitor(&watch, |told| told, config.clone())?;

    // A second actor asks for the monitor while `watch` holds it.
    let (unused, _) = unbounded_channel();
    let late = Watch { reports: unused }
        .spawn()
        .named("late")
        .on_system(&system)
        .await?;
    let refused = system.system_monitor(&late, |told| told, config);
    assert_eq!(refused, Err(MonitorError::Taken));
    let holder = system
        .system_monitor_settings()
        .expect("the monitor is held");
    println!("the monitor is held by {}", holder.monitor.id());

    let writing = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let clerk = Clerk {
        writing: writing.clone(),
        finish: finish.clone(),
    }
    .spawn()
    .named("clerk")
    .on_system(&system)
    .await?;

    // One long turn, and three notes that wait behind it.
    clerk.notify(Order::Report).await?;
    writing.notified().await;
    for _ in 0..3 {
        clerk.notify(Order::Note).await?;
    }
    for _ in 0..2 {
        let report = timeout(BOUND, reported.recv()).await?;
        println!("{}", report.expect("the monitor reports"));
    }

    // The turn ends, the notes are handled, and the mailbox is short again.
    finish.notify_one();
    let report = timeout(BOUND, reported.recv()).await?;
    println!("{}", report.expect("the monitor reports"));

    clerk.stop(StopReason::Graceful).await?;
    clerk.wait_stopped().await;
    watch.stop(StopReason::Graceful).await?;
    watch.wait_stopped().await;
    late.stop(StopReason::Graceful).await?;
    Ok(())
}
