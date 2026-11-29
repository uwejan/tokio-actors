//! A recurring timer whose period changes while it runs: the actor cancels
//! the timer it holds and arms a new one with `every_with`, whose factory
//! builds the message of each tick. A tick already queued when the old timer
//! is cancelled still arrives.

use tokio::time::Duration;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorResult, RecurringId, StopReason};

enum Msg {
    Tick,
    SetPeriod(Duration),
    Count,
}

struct Pulse {
    period: Duration,
    timer: Option<RecurringId>,
    ticks: u64,
}

impl Pulse {
    /// Arms the timer at the current period and keeps its id for the cancel.
    async fn arm(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        let id = ctx.every_with(self.period, || Msg::Tick).await?;
        self.timer = Some(id);
        Ok(())
    }
}

impl Actor for Pulse {
    type Message = Msg;
    type Response = u64;

    async fn on_started(&mut self, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        self.arm(ctx).await
    }

    async fn handle(&mut self, msg: Msg, ctx: &mut ActorContext<Self>) -> ActorResult<u64> {
        match msg {
            Msg::Tick => self.ticks += 1,
            Msg::SetPeriod(period) => {
                // The period was copied into the timer when it was armed, so
                // a new period needs a new timer: cancel, then arm.
                if let Some(old) = self.timer.take() {
                    ctx.cancel_timer(old);
                }
                self.period = period;
                self.arm(ctx).await?;
            }
            Msg::Count => {}
        }
        Ok(self.ticks)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pulse = Pulse {
        period: Duration::from_millis(100),
        timer: None,
        ticks: 0,
    }
    .spawn()
    .named("pulse")
    .await?;

    tokio::time::sleep(Duration::from_millis(350)).await;
    let slow = pulse.send(Msg::Count).await?;
    println!("ticks in 350 ms at a period of 100 ms: {slow}");

    pulse
        .send(Msg::SetPeriod(Duration::from_millis(20)))
        .await?;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let fast = pulse.send(Msg::Count).await? - slow;
    println!("ticks in 350 ms at a period of 20 ms: {fast}");

    pulse.stop(StopReason::Graceful).await?;
    pulse.wait_stopped().await;
    Ok(())
}
