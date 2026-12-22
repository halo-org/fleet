use crate::{Message, ModelResponse, SignalReceiver};
use alloc::vec::Vec;
use core::mem;
use futures_channel::oneshot;
use futures_util::{Stream, stream};

/// Access to one in-flight generation. Only the runtime can acknowledge a checkpoint.
pub struct Generation<'a> {
    changes: &'a mut SignalReceiver,
    sender: oneshot::Sender<Request>,
}

struct Request {
    checkpoint: Checkpoint,
    next: oneshot::Receiver<Self>,
}

pub struct Checkpoint {
    pub progress: Option<ModelResponse>,
    pub committed: oneshot::Sender<Vec<Message>>,
}

impl Generation<'_> {
    /// Waits for possible steering. Safe to race against provider activity.
    /// Hints may coalesce or arrive without any steering messages.
    pub async fn changed(&mut self) {
        self.changes.signal().await;
    }

    /// Commits an optional response and returns newly consumed steering in order.
    ///
    /// Supply only new, complete output and incremental usage. Fleet tool calls belong in
    /// the final response. A continuation must cover the prefix before the returned messages.
    /// After a restart those messages may arrive as ordinary input instead.
    /// If output or messages were committed the preview resets. Restart block indices at zero.
    ///
    /// Finish awaiting this operation before doing more work. If the commit conflicts or
    /// the generation is interrupted the runtime drops the stream instead of acknowledging.
    pub async fn checkpoint(&mut self, progress: Option<ModelResponse>) -> Vec<Message> {
        let (committed, receipt) = oneshot::channel();
        let (sender, next) = oneshot::channel();
        let request = Request {
            checkpoint: Checkpoint {
                progress,
                committed,
            },
            next,
        };
        assert!(mem::replace(&mut self.sender, sender).send(request).is_ok());
        receipt.await.expect("runtime owns the stream")
    }
}

pub fn channel(
    changes: &mut SignalReceiver,
) -> (Generation<'_>, impl Stream<Item = Checkpoint> + use<>) {
    let (sender, receiver) = oneshot::channel::<Request>();
    let requests = stream::unfold(receiver, async |receiver| {
        let request = receiver.await.ok()?;
        Some((request.checkpoint, request.next))
    });
    (Generation { changes, sender }, requests)
}
