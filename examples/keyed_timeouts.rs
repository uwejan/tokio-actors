//! One machine for many keys, its time-outs returned as tokens. A worker
//! keeps one state machine under a `Harness`. The machine holds a row per
//! session and sets a generic time-out named by the session's key, so each
//! key has a time-out of its own. Every setting leaves the harness with an
//! id: the worker arms one of its own timers per setting, and the timer's
//! message brings the id back. An id whose setting was replaced by a later
//! use of the session, or cancelled when the session closed, reads stale and
//! does nothing.

use std::collections::HashMap;
use std::time::Duration;

use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::statem::{
    Fired, Harness, StateMachine, StatemContext, StatemEvent, Step, TimeoutId, Transition,
};
use tokio_actors::{ActorError, ActorResult, StopReason};

type Key = &'static str;

enum Ev {
    /// The session was used: it idles out after this long without a use.
    Use(Key, Duration),
    Close(Key),
    Idle,
}

/// One row per open session: how often it was used.
struct Sessions {
    rows: HashMap<Key, u32>,
}

impl StateMachine for Sessions {
    type State = ();
    type Event = Ev;
    type Call = ();
    type Reply = ();
    type TimerName = Key;

    fn handle_event(
        &mut self,
        _: &(),
        event: StatemEvent<Self>,
        cx: &mut StatemContext<'_, Self>,
    ) -> Transition<()> {
        match event {
            StatemEvent::Cast(Ev::Use(key, idle)) => {
                *self.rows.entry(key).or_default() += 1;
                // A setting under a name that has one replaces it.
                cx.timeout(key, idle, Ev::Idle);
            }
            StatemEvent::Cast(Ev::Close(key)) => {
                self.rows.remove(key);
                cx.cancel_timeout(&key);
            }
            StatemEvent::Timeout(key, Ev::Idle) => {
                let uses = self.rows.remove(key).unwrap_or(0);
                println!("session {key} idled out (uses: {uses})");
            }
            _ => {}
        }
        Transition::Keep
    }
}

enum Msg {
    Events(Vec<Ev>),
    Fired(TimeoutId<Key>),
}

struct Worker {
    sessions: Harness<Sessions>,
    /// The timers armed whose message has not come back.
    armed: usize,
}

impl Worker {
    // One one-shot timer per setting, its message carrying the setting's id.
    // No timer is cancelled: a setting that was replaced or cancelled comes
    // back all the same, and its id reads stale.
    async fn arm(&mut self, step: Step<Sessions>, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        for (id, after) in step.set {
            if !after.is_zero() {
                ctx.schedule(Msg::Fired(id)).after(after).await?;
                self.armed += 1;
            }
        }
        Ok(())
    }
}

impl Actor for Worker {
    type Message = Msg;
    type Response = ();

    async fn handle(&mut self, msg: Msg, ctx: &mut ActorContext<Self>) -> ActorResult<()> {
        match msg {
            // The events of one message are fed in one turn, so a setting
            // replaced or cancelled among them is stale before the actor
            // handles any timer message, whatever the clock does.
            Msg::Events(events) => {
                for event in events {
                    let step = self.sessions.cast(event);
                    self.arm(step, ctx).await?;
                }
            }
            Msg::Fired(id) => {
                self.armed -= 1;
                let step = self.sessions.fire_id(&id);
                if step.stale {
                    if let Fired::Named(key) = id.kind() {
                        println!("a stale time-out of session {key} is dropped");
                    }
                }
                self.arm(step, ctx).await?;
                if self.armed == 0 {
                    ctx.stop(StopReason::Graceful)
                        .map_err(|e| ActorError::user(e.to_string()))?;
                }
            }
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (sessions, _) = Harness::new(
        Sessions {
            rows: HashMap::new(),
        },
        (),
    );
    let worker = Worker { sessions, armed: 0 }.spawn().await?;
    let ms = Duration::from_millis;
    worker
        .send(Msg::Events(vec![
            Ev::Use("a", ms(40)),
            Ev::Use("b", ms(80)),
            Ev::Use("c", ms(120)),
            // A second use of `a` replaces its time-out, and closing `c`
            // cancels the one `c` had.
            Ev::Use("a", ms(160)),
            Ev::Close("c"),
        ]))
        .await?;
    worker.wait_stopped().await;
    Ok(())
}
