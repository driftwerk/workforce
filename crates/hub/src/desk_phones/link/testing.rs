//! A phone's end of a link.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use workforce_phone_link::envelope::Reason;
use workforce_phone_link::{
    Connection, Event, Priority, ResetReason, StreamId, Welcome, MAX_CHUNK,
};

pub(super) async fn soon<T>(what: &str, answer: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), answer)
        .await
        .unwrap_or_else(|_| panic!("waited too long for {what}"))
}

/// The messages of one connection, whatever they come over.
pub(super) struct Way {
    pub comes: mpsc::Receiver<Result<Bytes, Reason>>,
    pub goes: mpsc::Sender<Bytes>,
}

impl Way {
    pub(super) async fn send_all(&self, link: &mut Connection) -> Result<(), Reason> {
        while let Some(message) = link.outgoing(Instant::now()).unwrap() {
            self.goes
                .send(message.into())
                .await
                .map_err(|_| Reason::Lost)?;
        }
        Ok(())
    }

    pub(super) async fn next(&mut self) -> Result<Bytes, Reason> {
        self.comes.recv().await.unwrap_or(Err(Reason::Lost))
    }
}

/// What happens next to a phone that dials.
pub(super) async fn next_event(link: &mut Connection, way: &mut Way) -> Result<Event, Reason> {
    loop {
        way.send_all(link).await?;
        let message = way.next().await?;
        if let Some(event) = link.receive(&message, Instant::now()).unwrap() {
            return Ok(event);
        }
    }
}

/// What the computer says to a phone that dials.
pub(super) async fn greeted(link: &mut Connection, way: &mut Way) -> Result<Welcome, Reason> {
    match next_event(link, way).await? {
        Event::Welcomed(welcome) => Ok(welcome),
        other => panic!("{other:?}"),
    }
}

/// A phone let in. Dropped, it leaves.
pub(super) struct OnLink {
    opens: mpsc::Sender<(Bytes, DuplexStream)>,
    ended: JoinHandle<Reason>,
}

impl Drop for OnLink {
    fn drop(&mut self) {
        self.ended.abort();
    }
}

impl OnLink {
    pub(super) fn new(link: Connection, way: Way) -> Self {
        let (opens, opened) = mpsc::channel(1);
        Self {
            opens,
            ended: tokio::spawn(pump(link, way, opened)),
        }
    }

    /// Waits until the computer or the relay ends it: why.
    pub(super) async fn over(&mut self) -> Reason {
        soon("the connection to end", &mut self.ended)
            .await
            .unwrap()
    }

    pub(super) async fn open(&self, head: impl Into<Bytes>) -> DuplexStream {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        self.opens.send((head.into(), theirs)).await.unwrap();
        ours
    }

    pub(super) async fn socket(
        &self,
        path: &str,
    ) -> tokio_tungstenite::WebSocketStream<DuplexStream> {
        let stream = self.open(Bytes::new()).await;
        let dialed = tokio_tungstenite::client_async(format!("ws://phone{path}"), stream);
        soon("a socket", dialed).await.unwrap().0
    }

    /// The whole answer to one request, as it was sent.
    pub(super) async fn ask(&self, method: &str, path: &str, body: &str) -> String {
        let head = format!(
            "{method} {path} HTTP/1.1\r\nhost: phone\r\ncontent-type: application/json\r\n\
             content-length: {}\r\n\r\n",
            body.len()
        );
        let mut stream = self.open(head).await;
        stream.write_all(body.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        rest(&mut stream).await
    }
}

/// Everything more a stream says.
pub(super) async fn rest(stream: &mut DuplexStream) -> String {
    let mut said = String::new();
    soon("an answer to end", stream.read_to_string(&mut said))
        .await
        .unwrap();
    said
}

enum Did {
    Say(Bytes),
    End,
    Took(usize),
    Leave,
}

async fn pump(
    mut link: Connection,
    mut way: Way,
    mut opened: mpsc::Receiver<(Bytes, DuplexStream)>,
) -> Reason {
    let (does, mut did) = mpsc::channel(64);
    let mut saying: HashMap<StreamId, (BytesMut, bool)> = HashMap::new();
    let mut hears: HashMap<StreamId, mpsc::UnboundedSender<Bytes>> = HashMap::new();
    loop {
        saying.retain(|id, (waits, ends)| {
            let now = waits.len().min(link.capacity(*id));
            let _ = link.send(*id, waits.split_to(now).freeze());
            let over = *ends && waits.is_empty();
            if over {
                let _ = link.end(*id);
            }
            !over
        });
        // One that can't be sent to may still have said something.
        let _ = way.send_all(&mut link).await;
        tokio::select! {
            came = way.next() => {
                let message = match came {
                    Ok(message) => message,
                    Err(reason) => return reason,
                };
                match link.receive(&message, Instant::now()).unwrap() {
                    Some(Event::Data(id, data)) => {
                        if let Some(hears) = hears.get(&id) {
                            let _ = hears.send(data);
                        }
                    }
                    Some(Event::Ended(id)) => {
                        hears.remove(&id);
                    }
                    Some(Event::Reset(id, _)) => {
                        hears.remove(&id);
                        saying.remove(&id);
                    }
                    Some(Event::Writable(_)) | None => {}
                    Some(other) => panic!("{other:?}"),
                }
            }
            Some((head, stream)) = opened.recv() => {
                let id = link.open(Priority::Normal, head).unwrap();
                let (hear, heard) = mpsc::unbounded_channel();
                hears.insert(id, hear);
                saying.insert(id, (BytesMut::new(), false));
                let (reads, writes) = tokio::io::split(stream);
                tokio::spawn(say(id, reads, does.clone()));
                tokio::spawn(hear_all(id, writes, heard, does.clone()));
            }
            Some((id, done)) = did.recv() => match done {
                Did::Say(data) => {
                    if let Some((waits, _)) = saying.get_mut(&id) {
                        waits.extend_from_slice(&data);
                    }
                }
                Did::End => {
                    if let Some((_, ends)) = saying.get_mut(&id) {
                        *ends = true;
                    }
                }
                Did::Took(bytes) => link.took(id, bytes),
                Did::Leave => {
                    saying.remove(&id);
                    link.reset(id, ResetReason::Cancelled);
                }
            }
        }
    }
}

async fn say(
    id: StreamId,
    mut reads: tokio::io::ReadHalf<DuplexStream>,
    does: mpsc::Sender<(StreamId, Did)>,
) {
    loop {
        let mut piece = BytesMut::with_capacity(MAX_CHUNK);
        if !matches!(reads.read_buf(&mut piece).await, Ok(1..)) {
            break;
        }
        if does.send((id, Did::Say(piece.freeze()))).await.is_err() {
            return;
        }
    }
    let _ = does.send((id, Did::End)).await;
}

/// Gives the test what came, and says it was taken only once it was: a test
/// that stops reading is a phone that does. What came before the connection
/// ended is given all the same.
async fn hear_all(
    id: StreamId,
    mut writes: tokio::io::WriteHalf<DuplexStream>,
    mut heard: mpsc::UnboundedReceiver<Bytes>,
    does: mpsc::Sender<(StreamId, Did)>,
) {
    while let Some(data) = heard.recv().await {
        if writes.write_all(&data).await.is_err() {
            let _ = does.send((id, Did::Leave)).await;
            return;
        }
        let _ = does.send((id, Did::Took(data.len()))).await;
    }
    let _ = writes.shutdown().await;
}
