//! A reply answered by another actor, in a later turn. The asker puts the
//! sending half of a one-shot channel in its message and waits on the other
//! half. The desk that takes the question does not answer it: it hands the
//! question on to a clerk, the reply inside it, and the clerk keeps it until
//! the price arrives in a later message. A reply dropped unanswered, here
//! with the clerk's end, wakes the asker with an error, so every question
//! ends.

use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_actors::actor::{context::ActorContext, Actor, ActorExt};
use tokio_actors::{ActorHandle, ActorResult, StopReason};

const WAIT: Duration = Duration::from_secs(20);

/// What a number of boxes costs, with the reply the answer goes to.
struct Question {
    boxes: u32,
    reply: oneshot::Sender<u32>,
}

enum ClerkMsg {
    /// A question handed on by the desk.
    Held(Question),
    /// The price of one box arrived: every held question can be answered.
    Price(u32),
}

struct Clerk {
    held: Vec<Question>,
}

impl Actor for Clerk {
    type Message = ClerkMsg;
    type Response = ();

    async fn handle(&mut self, msg: ClerkMsg, _: &mut ActorContext<Self>) -> ActorResult<()> {
        match msg {
            ClerkMsg::Held(question) => self.held.push(question),
            ClerkMsg::Price(price) => {
                for question in self.held.drain(..) {
                    // An asker that stopped waiting dropped its half; the
                    // send then hands the value back and nothing is owed.
                    let _ = question.reply.send(question.boxes * price);
                }
            }
        }
        Ok(())
    }
}

struct Desk {
    clerk: ActorHandle<Clerk>,
}

impl Actor for Desk {
    type Message = Question;
    type Response = ();

    // The desk's own response says only that its turn is over. The reply
    // moves with the question, so after this turn the desk holds nothing of
    // it. A hand-off the clerk cannot take drops the question and the reply
    // with it, which the asker reads as unanswered.
    async fn handle(&mut self, question: Question, _: &mut ActorContext<Self>) -> ActorResult<()> {
        let _ = self.clerk.notify(ClerkMsg::Held(question)).await;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let clerk = Clerk { held: Vec::new() }.spawn().await?;
    let desk = Desk {
        clerk: clerk.clone(),
    }
    .spawn()
    .await?;

    // `send` returns when the desk's turn is over, so the question is in the
    // clerk's mailbox ahead of the price sent next.
    let (reply, answer) = oneshot::channel();
    desk.send(Question { boxes: 3, reply }).await?;
    clerk.send(ClerkMsg::Price(4)).await?;
    println!("three boxes cost {}", timeout(WAIT, answer).await??);

    // A question the clerk has not answered when it ends is dropped with
    // it, held in its state or still in its mailbox.
    let (reply, answer) = oneshot::channel();
    desk.send(Question { boxes: 5, reply }).await?;
    clerk.stop(StopReason::Graceful).await?;
    clerk.wait_stopped().await;
    match timeout(WAIT, answer).await? {
        Ok(cost) => println!("five boxes cost {cost}"),
        Err(_) => println!("five boxes: the clerk ended without an answer"),
    }

    desk.stop(StopReason::Graceful).await?;
    desk.wait_stopped().await;
    Ok(())
}
