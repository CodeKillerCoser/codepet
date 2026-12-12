//! Multiplexed message admission and stream lifetimes, independent of Provider RPC types.
mod budget;
mod io;

use super::{error::TransportError, handshake};
use crate::generated::ProviderTransportLimits;
pub use budget::Class;
use budget::Resources;
use futures::{
    future::poll_fn,
    io::{AsyncReadExt, AsyncWriteExt},
};
use io::{timed_read, timed_write, FrameBoundedIo, Pipe};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, OwnedSemaphorePermit},
    task::JoinHandle,
};
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::protocol::{MESSAGE_HEADER_BYTES as HEADER_BYTES, MESSAGE_VERSION, MESSAGE_GRANT, MESSAGE_EVENT_ACK, MESSAGE_ENCODED_LENGTH_OFFSET, MESSAGE_DECODED_LENGTH_OFFSET, MESSAGE_VERSION_OFFSET, MESSAGE_CLASS_OFFSET};

/// The upper message layer supplies encoding and lane policy. Encoding/decoding run under
/// transport-owned worker and byte permits; adapters must honor the supplied byte bounds.
pub trait MessageCodec: Send + Sync + 'static {
    type Message: Send + 'static;
    type Error: From<TransportError> + Send + 'static;
    const MIN_ENCODED_BYTES: usize;
    fn encode_json(_message: &Self::Message, _cap: usize) -> Result<Vec<u8>, Self::Error> {
        Err(TransportError::new("codec does not support JSON profiles").into())
    }
    fn decode_json(_bytes: &[u8]) -> Result<Self::Message, Self::Error> {
        Err(TransportError::new("codec does not support JSON profiles").into())
    }

    fn classify(message: &Self::Message, small_message_bytes: usize) -> Result<Class, Self::Error>;
    fn encode(
        message: &Self::Message,
        encoded_cap: usize,
        decoded_cap: usize,
    ) -> Result<(Vec<u8>, usize), Self::Error>;
    fn decode(frame: &[u8], decoded: usize, class: Class) -> Result<Self::Message, Self::Error>;
    /// Return Control to keep the reply on the control reserve, or None for normal classification.
    fn response_class(message: &Self::Message) -> Option<Class>;
}

fn error<C: MessageCodec>(message: impl ToString) -> C::Error {
    TransportError::new(message).into()
}

/// Keeps receive bytes (and optional serial slot) charged until the caller releases the decoded message.
#[derive(Debug)]
pub struct Received<M> {
    pub message: M,
    _bytes: OwnedSemaphorePermit,
    _slot: Option<OwnedSemaphorePermit>,
}
impl<M> Received<M> {
    pub(crate) fn new(message: M, bytes: OwnedSemaphorePermit, slot: OwnedSemaphorePermit) -> Self {
        Self {
            message,
            _bytes: bytes,
            _slot: Some(slot),
        }
    }
    pub(crate) fn with_bytes(message: M, bytes: OwnedSemaphorePermit) -> Self {
        Self {
            message,
            _bytes: bytes,
            _slot: None,
        }
    }
    pub fn into_parts(self) -> (M, MessagePermit) {
        (
            self.message,
            MessagePermit {
                _bytes: self._bytes,
                _slot: self._slot,
            },
        )
    }
}
#[derive(Debug)]
pub struct MessagePermit {
    _bytes: OwnedSemaphorePermit,
    _slot: Option<OwnedSemaphorePermit>,
}
pub struct Incoming<C: MessageCodec> {
    stream: yamux::Stream,
    peer: Connection<C>,
    control: bool,
}
/// Aborting the owner also stops connection I/O; no detached transport driver survives process teardown.
pub struct Driver<E> {
    task: JoinHandle<Result<(), E>>,
}
impl<E> Driver<E> {
    pub(crate) fn new(task: JoinHandle<Result<(), E>>) -> Self {
        Self { task }
    }
    pub fn abort(&self) {
        self.task.abort();
    }
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}
impl<E> Drop for Driver<E> {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl<E> std::future::Future for Driver<E> {
    type Output = Result<Result<(), E>, tokio::task::JoinError>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.task).poll(cx)
    }
}
pub struct Connection<C: MessageCodec> {
    open: mpsc::Sender<oneshot::Sender<Result<yamux::Stream, C::Error>>>,
    send: Arc<Resources>,
    receive: Arc<Resources>,
    stop: tokio::sync::watch::Sender<bool>,
    codec: std::marker::PhantomData<C>,
}

impl<C: MessageCodec> Clone for Connection<C> {
    fn clone(&self) -> Self {
        Self {
            open: self.open.clone(),
            send: self.send.clone(),
            receive: self.receive.clone(),
            stop: self.stop.clone(),
            codec: std::marker::PhantomData,
        }
    }
}

impl<C: MessageCodec> Connection<C> {
    /// Completes the bounded bootstrap before returning. The driver must live as long as the peer.
    pub async fn connect<R, W>(
        reader: R,
        writer: W,
        host: bool,
        limits: ProviderTransportLimits,
    ) -> Result<(Self, mpsc::Receiver<Incoming<C>>, Driver<C::Error>), C::Error>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut io = Pipe { reader, writer }.compat();
        let remote = handshake::negotiate(&mut io, host, &limits).await?;
        const MAX_NUM_STREAMS: usize = 128;
        const MAX_QUEUED_INCOMING: usize = 128;
        let mut config = yamux::Config::default();
        // Both directions and reply streams share the connection window. Upper protocol bound is 112.
        config.set_max_num_streams(MAX_NUM_STREAMS);
        config.set_max_connection_receive_window(Some(limits.connection_window_bytes as usize));
        config.set_split_send_size(
            remote
                .max_frame_payload_bytes
                .min(limits.max_frame_payload_bytes) as usize,
        );
        // A peer may send GOAWAY/EOF immediately after its final response. Drain bytes already
        // received by a stream before reporting closure, including during provider.shutdown.
        config.set_read_after_close(true);
        let io = FrameBoundedIo::new(
            io,
            limits.max_frame_payload_bytes as usize,
            Duration::from_millis(limits.idle_timeout_ms),
        );
        let mut connection = yamux::Connection::new(
            io,
            config,
            if host {
                yamux::Mode::Client
            } else {
                yamux::Mode::Server
            },
        );
        let (open, mut requests) =
            mpsc::channel::<oneshot::Sender<Result<yamux::Stream, C::Error>>>(64);
        let (incoming, receiver) = mpsc::channel(MAX_NUM_STREAMS);
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let peer = Self {
            open,
            send: Arc::new(Resources::new(remote)),
            receive: Arc::new(Resources::new(limits)),
            stop,
            codec: std::marker::PhantomData,
        };
        let driver_peer = peer.clone();
        let driver = tokio::spawn(async move {
            let mut pending = None;
            let mut queued_incoming = std::collections::VecDeque::<Incoming<C>>::new();
            let mut incoming_permit: Option<
                Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Result<
                                    mpsc::OwnedPermit<Incoming<C>>,
                                    mpsc::error::SendError<()>,
                                >,
                            > + Send,
                    >,
                >,
            > = None;
            let progress = poll_fn(|cx| {
                while let Some(next_incoming) = queued_incoming.pop_front() {
                    match incoming.try_send(next_incoming) {
                        Ok(()) => {
                            incoming_permit = None;
                            continue;
                        }
                        Err(mpsc::error::TrySendError::Full(item)) => {
                            queued_incoming.push_front(item);
                            let fut = incoming_permit.get_or_insert_with(|| {
                                Box::pin(incoming.clone().reserve_owned())
                            });
                            match fut.as_mut().poll(cx) {
                                Poll::Ready(Ok(permit)) => {
                                    incoming_permit = None;
                                    if let Some(item) = queued_incoming.pop_front() {
                                        permit.send(item);
                                    }
                                    cx.waker().wake_by_ref();
                                }
                                Poll::Ready(Err(_)) => return Poll::Ready(Ok(())),
                                Poll::Pending => {}
                            }
                            break;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return Poll::Ready(Ok(())),
                    }
                }
                match connection.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(stream))) => {
                        let item = Incoming {
                            stream,
                            peer: driver_peer.clone(),
                            control: false,
                        };
                        if queued_incoming.is_empty() {
                            match incoming.try_send(item) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(item)) => {
                                    queued_incoming.push_back(item);
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    return Poll::Ready(Ok(()));
                                }
                            }
                        } else if queued_incoming.len() < MAX_QUEUED_INCOMING {
                            queued_incoming.push_back(item);
                        }
                        // If both `incoming` and `queued_incoming` are saturated, dropping `item`
                        // resets only the excess stream instead of killing the Yamux connection.
                        cx.waker().wake_by_ref();
                    }
                    Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(error::<C>(e))),
                    Poll::Ready(None) => return Poll::Ready(Ok(())),
                    Poll::Pending => {}
                }
                if pending.is_none() {
                    if let Poll::Ready(Some(sender)) = requests.poll_recv(cx) {
                        pending = Some(sender);
                    }
                }
                if pending.as_ref().is_some_and(|s| s.is_closed()) {
                    pending.take();
                    cx.waker().wake_by_ref();
                }
                if pending.is_some() {
                    if let Poll::Ready(result) = connection.poll_new_outbound(cx) {
                        let _ = pending.take().unwrap().send(result.map_err(error::<C>));
                        cx.waker().wake_by_ref();
                    }
                }
                Poll::Pending
            });
            let result = tokio::select! {
                result = progress => result,
                _ = stopped.changed() => {
                    tokio::time::timeout(Duration::from_secs(2), poll_fn(|cx| connection.poll_close(cx))).await.map_err(|_| error::<C>("connection close timeout"))?.map_err(error::<C>)
                }
            };
            driver_peer.stop.send_replace(true);
            result
        });
        Ok((peer, receiver, Driver { task: driver }))
    }

    pub fn close(&self) {
        self.stop.send_replace(true);
    }
    pub fn is_closed(&self) -> bool {
        *self.stop.borrow()
    }
    pub fn stream_timeout(&self) -> Duration {
        Duration::from_millis(
            self.send
                .limits
                .stream_timeout_ms
                .min(self.receive.limits.stream_timeout_ms),
        )
    }

    async fn open_stream(&self) -> Result<yamux::Stream, C::Error> {
        let (sender, receiver) = oneshot::channel();
        self.open.send(sender).await.map_err(error::<C>)?;
        receiver.await.map_err(error::<C>)?
    }

    pub async fn exchange(&self, message: C::Message) -> Result<Received<C::Message>, C::Error> {
        tokio::time::timeout(self.stream_timeout(), async {
            let class = C::classify(&message, self.send.limits.small_message_bytes as usize)?;
            let _slot = self.send.lanes[class as usize]
                .slots
                .clone()
                .acquire_owned()
                .await
                .map_err(error::<C>)?;
            let mut stream = self.open_stream().await?;
            self.write_message(&mut stream, message, class).await?;
            let response = self.read_message(&mut stream).await?;
            stream.close().await.map_err(error::<C>)?;
            Ok(response)
        })
        .await
        .map_err(|_| error::<C>("stream lifetime exceeded"))?
    }

    /// Awaiting the acknowledgement preserves event delivery order without blocking RPC streams.
    pub async fn send_event(&self, message: C::Message) -> Result<(), C::Error> {
        tokio::time::timeout(self.stream_timeout(), async {
            let class = C::classify(&message, self.send.limits.small_message_bytes as usize)?;
            let _slot = self.send.lanes[class as usize]
                .slots
                .clone()
                .acquire_owned()
                .await
                .map_err(error::<C>)?;
            let mut stream = self.open_stream().await?;
            self.write_message(&mut stream, message, class).await?;
            let mut ack = [0];
            timed_read(&mut stream, &mut ack, self.send.idle()).await?;
            if ack != [MESSAGE_EVENT_ACK] {
                return Err(error::<C>("invalid event acknowledgement"));
            }
            stream.close().await.map_err(error::<C>)
        })
        .await
        .map_err(|_| error::<C>("event lifetime exceeded"))?
    }

    async fn write_message(
        &self,
        stream: &mut yamux::Stream,
        message: C::Message,
        class: Class,
    ) -> Result<(), C::Error> {
        let lane = &self.send.lanes[class as usize];
        let (encoded_cap, decoded_cap) = self.send.caps(class);
        // Charge the maximum possible transient serialized buffers before encoding, including in a cancelled worker.
        let permit = lane
            .bytes
            .clone()
            .acquire_many_owned((encoded_cap + decoded_cap) as u32)
            .await
            .map_err(error::<C>)?;
        let worker = lane
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(error::<C>)?;
        let (frame, decoded, mut permit) = tokio::task::spawn_blocking(move || {
            let _worker = worker;
            let (frame, decoded) = C::encode(&message, encoded_cap, decoded_cap)?;
            Ok::<_, C::Error>((frame, decoded, permit))
        })
        .await
        .map_err(error::<C>)??;
        // Serialization temporaries are gone. Retain only the encoded frame charge so another
        // bulk encoder can run while this stream is waiting for network/pipe progress.
        let surplus = permit.num_permits() - frame.len();
        drop(permit.split(surplus));
        let mut header = [0; HEADER_BYTES];
        header[MESSAGE_VERSION_OFFSET] = MESSAGE_VERSION;
        header[MESSAGE_CLASS_OFFSET] = class as u8;
        header[MESSAGE_ENCODED_LENGTH_OFFSET..MESSAGE_DECODED_LENGTH_OFFSET].copy_from_slice(&(frame.len() as u32).to_be_bytes());
        header[MESSAGE_DECODED_LENGTH_OFFSET..HEADER_BYTES].copy_from_slice(&(decoded as u32).to_be_bytes());
        timed_write(stream, &header, self.send.idle()).await?;
        let mut grant = [0];
        timed_read(stream, &mut grant, self.send.idle()).await?;
        if grant != [MESSAGE_GRANT] {
            return Err(error::<C>("message admission rejected"));
        }
        timed_write(stream, &frame, self.send.idle()).await?;
        drop(permit);
        Ok(())
    }

    async fn read_message(
        &self,
        stream: &mut yamux::Stream,
    ) -> Result<Received<C::Message>, C::Error> {
        let mut header = [0; HEADER_BYTES];
        // Waiting for an application reply is governed by the RPC/stream deadline, not transfer idle time.
        timed_read(stream, &mut header[..1], self.stream_timeout()).await?;
        timed_read(stream, &mut header[1..], self.receive.idle()).await?;
        if header[MESSAGE_VERSION_OFFSET] != MESSAGE_VERSION {
            return Err(error::<C>("invalid message envelope version"));
        }
        let class = Class::parse(header[MESSAGE_CLASS_OFFSET])?;
        let encoded = u32::from_be_bytes(header[MESSAGE_ENCODED_LENGTH_OFFSET..MESSAGE_DECODED_LENGTH_OFFSET].try_into().unwrap()) as usize;
        let decoded = u32::from_be_bytes(header[MESSAGE_DECODED_LENGTH_OFFSET..HEADER_BYTES].try_into().unwrap()) as usize;
        let (encoded_cap, decoded_cap) = self.receive.caps(class);
        if encoded < C::MIN_ENCODED_BYTES
            || encoded > encoded_cap
            || decoded == 0
            || decoded > decoded_cap
        {
            return Err(error::<C>("declared message size exceeds receive limits"));
        }
        let lane = &self.receive.lanes[class as usize];
        // Apply bounded backpressure for active receive slots, releasing the slot once decoding
        // completes while keeping the byte budget charged inside `Received` until downstream drops it.
        let slot = tokio::time::timeout(
            self.receive.idle(),
            lane.slots.clone().acquire_owned(),
        )
        .await
        .map_err(|_| error::<C>("receive lane admission timed out"))?
        .map_err(error::<C>)?;
        let bytes = tokio::time::timeout(
            self.receive.idle(),
            lane.bytes
                .clone()
                .acquire_many_owned((encoded + decoded) as u32),
        )
        .await
        .map_err(|_| error::<C>("receive budget admission timed out"))?
        .map_err(error::<C>)?;
        timed_write(stream, &[MESSAGE_GRANT], self.receive.idle()).await?;
        let mut frame = vec![0; encoded];
        timed_read(stream, &mut frame, self.receive.idle()).await?;
        let worker = lane
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(error::<C>)?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let _worker = worker;
            let message = C::decode(&frame, decoded, class)?;
            Ok(Received::with_bytes(message, bytes))
        })
        .await
        .map_err(error::<C>)?
    }
}

impl<C: MessageCodec> Incoming<C> {
    pub async fn receive(&mut self) -> Result<Received<C::Message>, C::Error> {
        let message = self.peer.read_message(&mut self.stream).await?;
        self.control = C::response_class(&message.message) == Some(Class::Control);
        Ok(message)
    }
    pub async fn respond(mut self, message: C::Message) -> Result<(), C::Error> {
        self.write_response(message, None).await?;
        self.finish().await
    }

    // The message adapter decides whether an encoding failure has a protocol-specific fallback.
    pub async fn write_response(
        &mut self,
        message: C::Message,
        class: Option<Class>,
    ) -> Result<(), C::Error> {
        let class = if self.control {
            Class::Control
        } else {
            match class {
                Some(class) => class,
                None => C::classify(&message, self.peer.send.limits.small_message_bytes as usize)?,
            }
        };
        self.peer
            .write_message(&mut self.stream, message, class)
            .await
    }

    pub async fn finish(mut self) -> Result<(), C::Error> {
        self.stream.close().await.map_err(error::<C>)
    }

    pub async fn acknowledge(mut self) -> Result<(), C::Error> {
        timed_write(&mut self.stream, &[MESSAGE_EVENT_ACK], self.peer.send.idle()).await?;
        self.stream.close().await.map_err(error::<C>)
    }
    /// While a request is executing, any additional inbound data or EOF cancels its waiter.
    pub async fn cancelled(&mut self) {
        let mut byte = [0];
        let _ = self.stream.read(&mut byte).await;
    }
}

#[cfg(test)]
mod tests;
