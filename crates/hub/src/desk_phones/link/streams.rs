//! What a connected phone asks: each of its streams is one HTTP/1.1
//! connection, served in memory by the routes built for that phone, for one
//! request. A stream's head is the first of its bytes, its data the rest. So
//! a WebSocket or an answer sent bit by bit is what it is on any port, and a
//! request cut off half way is never taken for a whole one.
//!
//! Nothing here waits for a request that doesn't take what comes, or for a
//! phone that doesn't take its answers: only that stream does.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::Router;
use bytes::{Bytes, BytesMut};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tokio::time::Instant;
use workforce_phone_link::envelope::Reason;
use workforce_phone_link::{Connection, Event, ResetReason, StreamId, MAX_CHUNK};

use super::line::Line;

const HEAD_WITHIN: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 32 * 1024;
const MAX_HEADERS: usize = 64;
/// How much of what a phone sent may wait for its requests to take it, over
/// all its streams.
const MAX_UNTAKEN: usize = 8 * 1024 * 1024;
/// Pieces of one answer that wait beside the one the link has.
const PIECES: usize = 2;
/// Streams a phone may open at once, and then a second.
const OPENED_AT_ONCE: f64 = 128.0;
const OPENED_A_SECOND: f64 = 20.0;

/// What a request says of its stream.
#[derive(Debug)]
enum Said {
    /// It took this many bytes of what came.
    Took(usize),
    Data(Bytes),
    /// Nothing follows.
    End,
    /// Its route failed.
    Failed,
}

struct Stream {
    /// What came that the request hasn't been handed.
    comes: BytesMut,
    /// Where it is handed on, one piece at a time, until all of it was.
    hand: Option<mpsc::Sender<Bytes>>,
    came_all: bool,
    /// Bytes that came and weren't taken, handed on or not.
    untaken: usize,
    goes: VecDeque<Bytes>,
    /// Lets the request give another piece.
    room: Arc<Semaphore>,
    gave_all: bool,
    ended: bool,
    serving: AbortHandle,
}

impl Stream {
    fn hand_on(&mut self) {
        match &self.hand {
            Some(hand) if !self.comes.is_empty() => {
                if let Ok(place) = hand.try_reserve() {
                    place.send(self.comes.split().freeze());
                }
            }
            Some(_) if self.came_all => self.hand = None,
            _ => {}
        }
    }
}

pub(super) struct Streams {
    routes: Router,
    open: HashMap<StreamId, Stream>,
    serving: JoinSet<()>,
    says: mpsc::Sender<(StreamId, Said)>,
    said: mpsc::Receiver<(StreamId, Said)>,
    untaken: usize,
    opening: Opening,
}

impl Streams {
    pub(super) fn new(routes: Router) -> Self {
        let (says, said) = mpsc::channel(64);
        Self {
            routes: routes.layer(axum::middleware::map_response(once)),
            open: HashMap::new(),
            serving: JoinSet::new(),
            says,
            said,
            untaken: 0,
            opening: Opening::new(Instant::now()),
        }
    }

    /// Carries what comes next, either way. Dropped before it is done, it has
    /// lost nothing.
    pub(super) async fn turn(
        &mut self,
        line: &mut Line,
        link: &mut Connection,
    ) -> Result<(), Reason> {
        self.fill(link);
        tokio::select! {
            stepped = line.step(link) => match stepped? {
                Some(event) => self.take(event, link),
                None => Ok(()),
            },
            (stream, said) = self.said() => {
                self.heard(stream, said, link);
                Ok(())
            }
        }
    }

    /// Takes what the phone did.
    fn take(&mut self, event: Event, link: &mut Connection) -> Result<(), Reason> {
        match event {
            Event::Opened { stream, head, .. } => {
                match self.opening.one_more(Instant::now()) {
                    true => self.serve(stream, head),
                    false => link.reset(stream, ResetReason::Failed),
                }
                Ok(())
            }
            Event::Data(id, data) => {
                let Some(stream) = self.open.get_mut(&id) else {
                    return Ok(());
                };
                stream.untaken += data.len();
                self.untaken += data.len();
                if self.untaken > MAX_UNTAKEN {
                    tracing::warn!("a phone sent more than its requests take: one was cut off");
                    self.cut(id);
                    link.reset(id, ResetReason::Failed);
                } else {
                    stream.comes.extend_from_slice(&data);
                    stream.hand_on();
                }
                Ok(())
            }
            Event::Ended(id) => {
                if let Some(stream) = self.open.get_mut(&id) {
                    stream.came_all = true;
                    stream.hand_on();
                }
                self.drop_done(id);
                Ok(())
            }
            Event::Reset(id, _) => {
                self.cut(id);
                Ok(())
            }
            Event::Writable(_) => Ok(()),
            Event::Words(_) | Event::Introduced { .. } | Event::Greeted(_) | Event::Welcomed(_) => {
                Err(Reason::Broke)
            }
        }
    }

    /// What one of the requests says next.
    async fn said(&mut self) -> (StreamId, Said) {
        loop {
            let done = tokio::select! {
                Some(said) = self.said.recv() => return said,
                Some(done) = self.serving.join_next() => done,
            };
            let failed = done.err().filter(JoinError::is_panic).and_then(|why| {
                self.open
                    .iter()
                    .find(|(_, stream)| stream.serving.id() == why.id())
                    .map(|(id, _)| *id)
            });
            if let Some(id) = failed {
                tracing::error!("a route failed on what a phone asked");
                return (id, Said::Failed);
            }
        }
    }

    fn heard(&mut self, id: StreamId, said: Said, link: &mut Connection) {
        let Some(stream) = self.open.get_mut(&id) else {
            return;
        };
        match said {
            Said::Took(bytes) => {
                stream.untaken -= bytes;
                self.untaken -= bytes;
                link.took(id, bytes);
                stream.hand_on();
                self.drop_done(id);
            }
            Said::Data(piece) => stream.goes.push_back(piece),
            Said::End => stream.gave_all = true,
            Said::Failed => {
                self.cut(id);
                link.reset(id, ResetReason::Failed);
            }
        }
    }

    /// Gives the link what it should have to choose from: a piece of every
    /// answer, and no more, so that the next message is the most urgent.
    fn fill(&mut self, link: &mut Connection) {
        let done: Vec<StreamId> = self
            .open
            .iter_mut()
            .filter_map(|(id, stream)| {
                if link.queued(*id) == 0 {
                    if let Some(piece) = stream.goes.front_mut() {
                        let sent = piece.split_to(piece.len().min(link.capacity(*id)));
                        let _ = link.send(*id, sent);
                        if piece.is_empty() {
                            stream.goes.pop_front();
                            stream.room.add_permits(1);
                        }
                    }
                }
                if stream.gave_all && stream.goes.is_empty() && !stream.ended {
                    stream.ended = true;
                    let _ = link.end(*id);
                    return Some(*id);
                }
                None
            })
            .collect();
        done.into_iter().for_each(|id| self.drop_done(id));
    }

    fn serve(&mut self, id: StreamId, head: Bytes) {
        let (hand, handed) = mpsc::channel(1);
        let room = Arc::new(Semaphore::new(PIECES));
        let serving = self.serving.spawn(serve_one(
            self.routes.clone(),
            head,
            handed,
            Arc::clone(&room),
            Says(id, self.says.clone()),
        ));
        self.open.insert(
            id,
            Stream {
                comes: BytesMut::new(),
                hand: Some(hand),
                came_all: false,
                untaken: 0,
                goes: VecDeque::new(),
                room,
                gave_all: false,
                ended: false,
                serving,
            },
        );
    }

    /// Forgets a stream both ends are done with.
    fn drop_done(&mut self, id: StreamId) {
        let done = self
            .open
            .get(&id)
            .is_some_and(|stream| stream.ended && stream.came_all && stream.untaken == 0);
        if done {
            self.open.remove(&id);
        }
    }

    /// Stops a request, whatever it was doing.
    fn cut(&mut self, id: StreamId) {
        if let Some(stream) = self.open.remove(&id) {
            self.untaken -= stream.untaken;
            stream.serving.abort();
        }
    }
}

/// Has a stream end with its first answer, so that nothing after its request
/// is read as another.
async fn once(mut answer: Response) -> Response {
    if answer.status() != StatusCode::SWITCHING_PROTOCOLS {
        answer
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    answer
}

struct Says(StreamId, mpsc::Sender<(StreamId, Said)>);

impl Says {
    async fn say(&self, said: Said) -> bool {
        self.1.send((self.0, said)).await.is_ok()
    }
}

async fn serve_one(
    routes: Router,
    head: Bytes,
    mut handed: mpsc::Receiver<Bytes>,
    room: Arc<Semaphore>,
    says: Says,
) {
    let (ours, theirs) = tokio::io::duplex(MAX_CHUNK);
    let (mut goes, mut comes) = tokio::io::split(ours);
    // The phone having sent all of its request is no reason to stop
    // answering it.
    let answered = http1::Builder::new()
        .half_close(true)
        .max_buf_size(MAX_HEAD)
        .max_headers(MAX_HEADERS)
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_WITHIN)
        .serve_connection(TokioIo::new(theirs), TowerToHyperService::new(routes))
        .with_upgrades();
    let coming = async {
        // What comes once the request takes no more is thrown away, so the
        // phone isn't left waiting to send it.
        let mut taken = comes.write_all(&head).await.is_ok();
        while let Some(piece) = handed.recv().await {
            taken = taken && comes.write_all(&piece).await.is_ok();
            if !says.say(Said::Took(piece.len())).await {
                return;
            }
        }
        let _ = comes.shutdown().await;
    };
    let going = async {
        while let Ok(place) = room.acquire().await {
            place.forget();
            let mut piece = BytesMut::with_capacity(MAX_CHUNK);
            let more = matches!(goes.read_buf(&mut piece).await, Ok(1..));
            let said = match more {
                true => Said::Data(piece.freeze()),
                false => Said::End,
            };
            if !says.say(said).await || !more {
                return;
            }
        }
    };
    let _ = tokio::join!(answered, coming, going);
}

/// How many more streams a phone may open now.
struct Opening {
    left: f64,
    at: Instant,
}

impl Opening {
    fn new(at: Instant) -> Self {
        Self {
            left: OPENED_AT_ONCE,
            at,
        }
    }

    fn one_more(&mut self, now: Instant) -> bool {
        let since = now.duration_since(self.at).as_secs_f64();
        self.left = (self.left + since * OPENED_A_SECOND).min(OPENED_AT_ONCE);
        self.at = now;
        let one = self.left >= 1.0;
        if one {
            self.left -= 1.0;
        }
        one
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::routing::{any, get, post};
    use futures::StreamExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_tungstenite::tungstenite::Message;
    use uuid::Uuid;
    use workforce_phone_link::envelope::ConnectionNo;
    use workforce_phone_link::{Access, Admission, Hello, LinkKeys, RoomId, Welcome, WINDOW};

    use super::*;
    use crate::desk_phones::link::line::FromRelay;
    use crate::desk_phones::link::testing::{greeted, rest, soon, OnLink, Way};

    /// A phone connected to `routes`, with nothing between them.
    async fn phone_of(routes: Router) -> OnLink {
        let [phone, computer] = [(); 2].map(|()| LinkKeys::generate().unwrap());
        let (room, id) = (RoomId([1; 32]), Uuid::new_v4());
        let hello = Hello {
            protocol: 1,
            features: Vec::new(),
        };
        let access = Access::Paired { phone: id };
        let mut dialed =
            Connection::dial(&room, &phone, &computer.public(), &access, &hello).unwrap();
        let admission = Admission::Paired {
            phone: id,
            key: phone.public(),
        };
        let mut answered = Connection::answer(&room, &computer, &admission).unwrap();

        let (to_computer, comes) = mpsc::channel(256);
        let (goes, mut from_computer) = mpsc::channel(8);
        let (to_phone, phone_comes) = mpsc::channel(8);
        let (phone_goes, mut from_phone) = mpsc::channel(8);
        let sent = to_computer.clone();
        tokio::spawn(async move {
            while let Some(Message::Binary(message)) = from_computer.recv().await {
                let (_, message) = ConnectionNo::unwrap(&message).unwrap();
                let there = to_phone.send(Ok(message)).await.is_ok();
                if !there || sent.send(FromRelay::Sent(1)).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(message) = from_phone.recv().await {
                if to_computer.send(FromRelay::Message(message)).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(async move {
            let mut line = Line::new(ConnectionNo(1), comes, goes);
            let greeting = line.event(&mut answered).await.unwrap();
            assert!(matches!(greeting, Event::Greeted(_)));
            let ready = Welcome::Ready {
                protocol: 1,
                features: Vec::new(),
                paired: None,
            };
            answered.welcome(&ready).unwrap();
            let mut streams = Streams::new(routes);
            while streams.turn(&mut line, &mut answered).await.is_ok() {}
        });
        let mut way = Way {
            comes: phone_comes,
            goes: phone_goes,
        };
        greeted(&mut dialed, &mut way).await.unwrap();
        OnLink::new(dialed, way)
    }

    /// A route that counts what reaches it.
    fn counted() -> (Router, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counts = Arc::clone(&count);
        let route = post(move |_: Bytes| {
            counts.fetch_add(1, Ordering::SeqCst);
            std::future::ready("counted")
        });
        (Router::new().route("/", route), count)
    }

    #[tokio::test]
    async fn an_answer_arrives_as_it_is_made() {
        let (says, said) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
        let said = futures::stream::unfold(said, |mut said| async move {
            said.recv().await.map(|next| (next, said))
        });
        let body = Arc::new(parking_lot::Mutex::new(Some(Body::from_stream(said))));
        let route = get(move || std::future::ready(body.lock().take().unwrap()));
        let phone = phone_of(Router::new().route("/", route)).await;
        let mut stream = phone.open("GET / HTTP/1.1\r\nhost: phone\r\n\r\n").await;
        let mut seen = String::new();
        for word in ["first", "second", "third"] {
            says.send(Ok(word.into())).unwrap();
            while !seen.contains(word) {
                let mut piece = BytesMut::new();
                let read = soon("a word", stream.read_buf(&mut piece)).await;
                assert_ne!(read.unwrap(), 0, "{seen}");
                seen.push_str(std::str::from_utf8(&piece).unwrap());
            }
        }
        drop(says);
        assert!(rest(&mut stream).await.ends_with("0\r\n\r\n"));
    }

    #[tokio::test]
    async fn an_answer_the_phone_doesnt_read_waits_and_holds_up_no_other() {
        let made = Arc::new(AtomicUsize::new(0));
        let makes = Arc::clone(&made);
        let endless = get(move || {
            let answer = Body::from_stream(futures::stream::repeat(()).map(move |()| {
                makes.fetch_add(MAX_CHUNK, Ordering::SeqCst);
                Ok::<_, std::io::Error>(Bytes::from_static(&[7; MAX_CHUNK]))
            }));
            std::future::ready(answer)
        });
        let (routes, _) = counted();
        let phone = phone_of(routes.route("/endless", endless)).await;
        let unread = phone
            .open("GET /endless HTTP/1.1\r\nhost: phone\r\n\r\n")
            .await;
        for _ in 0..20 {
            assert!(phone.ask("POST", "/", "").await.ends_with("counted"));
        }
        soon("the link's window to fill", async {
            while made.load(Ordering::SeqCst) < WINDOW {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let held = made.load(Ordering::SeqCst);
        assert!(held < 2 * WINDOW + 64 * MAX_CHUNK, "{held}");
        drop(unread);
    }

    #[tokio::test]
    async fn a_stream_is_one_request() {
        let (routes, count) = counted();
        let phone = phone_of(routes).await;
        let request = "POST / HTTP/1.1\r\nhost: phone\r\ncontent-length: 0\r\n\r\n";
        let mut stream = phone.open(request.repeat(3)).await;
        stream.write_all(request.as_bytes()).await.unwrap();
        let answer = rest(&mut stream).await;
        assert!(answer.contains("connection: close"), "{answer}");
        assert_eq!(answer.matches("HTTP/1.1").count(), 1, "{answer}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_cut_off_half_way_is_never_taken_for_a_whole_one() {
        let (routes, count) = counted();
        let phone = phone_of(routes).await;
        let mut stream = phone
            .open("POST / HTTP/1.1\r\nhost: phone\r\ncontent-length: 100\r\n\r\n")
            .await;
        stream.write_all(b"half of it").await.unwrap();
        stream.shutdown().await.unwrap();
        let answer = rest(&mut stream).await;
        assert!(!answer.contains("counted"), "{answer}");
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(phone.ask("POST", "/", "").await.ends_with("counted"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_head_ends_in_time_and_is_only_so_large() {
        let (routes, count) = counted();
        let phone = phone_of(routes).await;
        let asked = Instant::now();
        let mut stream = phone.open("POST / HTTP/1.1\r\nhost: ").await;
        rest(&mut stream).await;
        assert!(asked.elapsed() >= HEAD_WITHIN);

        for headers in [
            format!("much: {}\r\n", "x".repeat(2 * MAX_HEAD)),
            "many: x\r\n".repeat(MAX_HEADERS + 1),
        ] {
            let mut stream = phone.open("POST / HTTP/1.1\r\n").await;
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
            let answer = rest(&mut stream).await;
            assert!(answer.starts_with("HTTP/1.1 431"), "{answer}");
        }
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_route_that_fails_ends_its_stream_alone() {
        async fn fails() -> &'static str {
            panic!("this route fails")
        }
        let (routes, _) = counted();
        let phone = phone_of(routes.route("/fails", get(fails))).await;
        assert_eq!(phone.ask("GET", "/fails", "").await, "");
        assert!(phone.ask("POST", "/", "").await.ends_with("counted"));
    }

    #[tokio::test]
    async fn a_phone_that_sends_more_than_is_taken_loses_streams_not_its_link() {
        let (routes, _) = counted();
        let never = any(std::future::pending::<&'static str>);
        let phone = phone_of(routes.route("/never", never)).await;
        let head = format!(
            "POST /never HTTP/1.1\r\nhost: phone\r\ncontent-length: {}\r\n\r\n",
            2 * WINDOW
        );
        let mut answers = JoinSet::new();
        for _ in 0..60 {
            let mut stream = phone.open(head.clone()).await;
            answers.spawn(async move {
                let _ = stream.write_all(&vec![7; 2 * WINDOW]).await;
                rest(&mut stream).await
            });
        }
        let cut_off = soon("a stream to be cut off", answers.join_next()).await;
        assert_eq!(cut_off.unwrap().unwrap(), "");
        assert!(phone.ask("POST", "/", "").await.ends_with("counted"));
        assert!(!answers.is_empty(), "the others go on");
    }

    #[tokio::test]
    async fn a_phone_opens_so_many_streams_at_once_and_then_a_second() {
        let start = Instant::now();
        let mut opening = Opening::new(start);
        let opened =
            |opening: &mut Opening, now| (0..500).filter(|_| opening.one_more(now)).count();
        assert_eq!(opened(&mut opening, start), 128);
        assert_eq!(opened(&mut opening, start + Duration::from_secs(1)), 20);
        assert_eq!(opened(&mut opening, start + Duration::from_secs(3600)), 128);
    }
}
