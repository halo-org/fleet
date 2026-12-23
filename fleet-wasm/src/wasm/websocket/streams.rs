use super::{Data, Fault, Request, Writer, fleet::providers::websocket_streams as streams};
use crate::WasmState;
use core::{
    pin::Pin,
    task::{Context, Poll},
};
use futures_channel::oneshot;
use futures_util::{
    Sink as _, StreamExt as _,
    stream::{self, BoxStream},
};
use wasmtime::{
    StoreContextMut,
    component::{
        Accessor, Destination, FutureReader, HasSelf, Source, StreamConsumer, StreamProducer,
        StreamReader, StreamResult,
    },
};

struct Incoming(BoxStream<'static, Result<Data, Fault>>);

struct Outgoing {
    writer: Writer,
    flushing: bool,
    done: Option<oneshot::Sender<Result<(), Fault>>>,
}

impl streams::Host for WasmState {}

impl streams::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn connect(
        store: &Accessor<WasmState, Self>,
        target: Request,
        outgoing: StreamReader<Option<Data>>,
    ) -> wasmtime::Result<Result<streams::Connection, Fault>> {
        let outgoing = outgoing.guard(store);
        let (socket, header) = match super::connect(store, target).await {
            Ok(pair) => pair,
            Err(error) => return Ok(Err(error)),
        };
        let (writer, reader) = socket.split();
        let messages = stream::try_unfold(reader, |mut reader| async move {
            let message = super::receive(&mut reader).await?;
            Ok(Some((message, reader)))
        });
        let (done, result) = oneshot::channel();
        store.with(|mut access| {
            outgoing.into_stream().pipe(
                &mut access,
                Outgoing {
                    writer,
                    flushing: false,
                    done: Some(done),
                },
            )?;
            let incoming = StreamReader::new(&mut access, Incoming(messages.boxed()))?;
            let written = FutureReader::new(&mut access, async {
                wasmtime::error::Ok(result.await.unwrap_or(Err(Fault::Transport)))
            })?;
            Ok(Ok(streams::Connection {
                incoming,
                written,
                header,
            }))
        })
    }
}

impl StreamProducer<WasmState> for Incoming {
    type Item = Result<Data, Fault>;
    type Buffer = Option<Self::Item>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, WasmState>,
        mut destination: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if destination.remaining(&mut store) == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.0.poll_next_unpin(cx) {
            Poll::Ready(Some(result)) => {
                destination.set_buffer(Some(result));
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl StreamConsumer<WasmState> for Outgoing {
    type Item = Option<Data>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<WasmState>,
        mut source: Source<Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if !self.flushing {
            match Pin::new(&mut self.writer).poll_ready(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(_)) => return self.fail(Fault::Transport),
                Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
                Poll::Pending => return Poll::Pending,
            }
            let mut data = None;
            source.read(store, &mut data)?;
            let Some(data) = data else {
                return Poll::Ready(Ok(StreamResult::Completed));
            };
            let message = match super::message(data) {
                Ok(message) => message,
                Err(error) => return self.fail(error),
            };
            if Pin::new(&mut self.writer).start_send(message).is_err() {
                return self.fail(Fault::Transport);
            }
            self.flushing = true;
        }
        match Pin::new(&mut self.writer).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.flushing = false;
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Pending if !finish => Poll::Pending,
            _ => self.fail(Fault::Transport),
        }
    }
}

impl Outgoing {
    fn fail(&mut self, error: Fault) -> Poll<wasmtime::Result<StreamResult>> {
        if let Some(done) = self.done.take() {
            done.send(Err(error)).unwrap_or_default();
        }
        Poll::Ready(Ok(StreamResult::Dropped))
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            let result = if self.flushing {
                Err(Fault::Transport)
            } else {
                Ok(())
            };
            done.send(result).unwrap_or_default();
        }
    }
}
