//! Interruptible loopback transport for a single SSE subscription.
//!
//! The worker owns the socket, its readiness queue and all HTTP protocol state.
//! On Windows, shutting down a cloned TCP socket does not reliably interrupt an
//! already-blocked read. Wait for socket readiness or an explicit cancellation
//! on the same worker instead. ureq-proto owns all HTTP framing and dechunking.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use mio::{Events, Interest, Poll, Token, Waker};
use ureq_proto::BodyMode;
use ureq_proto::client::{Call, RecvResponseResult, SendRequestResult, state::RecvBody};
use ureq_proto::http::{Request, Response};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
// Reset on transport progress. A healthy stream can run for days with 15s heartbeats.
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const BUFFER_BYTES: usize = 64 * 1024;
// REST's ureq::Response::into_string limit. Successful event streams have
// no total length limit, only the decoder's per-frame and queue budgets.
const MAX_ERROR_BODY_BYTES: u64 = 10 * 1024 * 1024;
const CANCELLED: u8 = 1;
const REGISTERED: u8 = 2;

/// One worker, one registration, one cancellation. No UI-owned socket or join.
#[derive(Default)]
pub(crate) struct StreamStop {
    state: AtomicU8,
    signals: OnceLock<(Waker, Thread)>,
}

impl StreamStop {
    pub(crate) fn cancel(&self) {
        let was = self.state.fetch_or(CANCELLED, Ordering::AcqRel);
        if was == REGISTERED
            && let Some((wake, reader)) = self.signals.get()
        {
            reader.unpark();
            let _ = wake.wake();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) & CANCELLED != 0
    }

    fn check(&self) -> io::Result<()> {
        if self.is_cancelled() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    pub(super) fn register(&self) -> io::Result<Poll> {
        self.check()?;
        let poll = Poll::new()?;
        let wake = Waker::new(poll.registry(), Token(1))?;
        self.signals
            .set((wake, thread::current()))
            .map_err(|_| io::ErrorKind::AlreadyExists)?;
        // Either cancel sees REGISTERED and wakes us, or this sees CANCELLED
        // before the first wait. A plain flag plus OnceLock::get can race.
        if self.state.fetch_or(REGISTERED, Ordering::AcqRel) & CANCELLED != 0 {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(poll)
    }
}

struct Wire {
    socket: mio::net::TcpStream,
    poll: Poll,
    stop: Arc<StreamStop>,
    events: Events,
    bytes: Box<[u8]>,
    start: usize,
    end: usize,
}

impl Wire {
    /// Preserve unconsumed bytes across fragmented headers and chunk boundaries.
    fn fill(&mut self) -> io::Result<bool> {
        if self.start != 0 {
            self.bytes.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        if self.end == self.bytes.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            self.stop.check()?;
            let wait = deadline
                .checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)?;
            match self.socket.read(&mut self.bytes[self.end..]) {
                Ok(n) => {
                    self.end += n;
                    return Ok(n > 0);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            // A readiness notification may be spurious. Recheck cancellation
            // and retry the nonblocking read without extending the deadline.
            if let Err(e) = self.poll.poll(&mut self.events, Some(wait))
                && e.kind() != io::ErrorKind::Interrupted
            {
                return Err(e);
            }
        }
    }
}

fn invalid(_: ureq_proto::Error) -> io::Error {
    // Never format protocol errors, since they can include peer-supplied bytes.
    io::ErrorKind::InvalidData.into()
}

pub(super) fn open(
    request: Request<()>,
    stop: &Arc<StreamStop>,
) -> io::Result<Response<Box<dyn Read + Send + Sync>>> {
    let uri = request.uri();
    let port = uri.port_u16().ok_or(io::ErrorKind::InvalidInput)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let authority = addr.to_string();
    if port == 0
        || uri.scheme_str() != Some("http")
        || uri.authority().map(|a| a.as_str()) != Some(authority.as_str())
        || uri.path() != "/v1/events"
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let poll = stop.register()?;
    let mut send = Call::new(request).map_err(invalid)?.proceed();
    let mut bytes = vec![0; BUFFER_BYTES].into_boxed_slice();
    let n = send.write(&mut bytes).map_err(invalid)?;
    let Some(SendRequestResult::RecvResponse(mut head)) = send.proceed().map_err(invalid)? else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    // The address is a literal loopback socket. No resolver, proxy, redirect
    // or second endpoint can receive the bearer token.
    stop.check()?;
    let mut socket = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stop.check()?;
    socket.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    socket.write_all(&bytes[..n])?;
    socket.set_nonblocking(true)?;
    let mut socket = mio::net::TcpStream::from_std(socket);
    poll.registry()
        .register(&mut socket, Token(0), Interest::READABLE)?;
    let mut wire = Wire {
        socket,
        poll,
        stop: Arc::clone(stop),
        bytes,
        events: Events::with_capacity(2),
        start: 0,
        end: 0,
    };
    let mut total = 0;
    let response = loop {
        let (used, response) = head
            .try_response(&wire.bytes[wire.start..wire.end], false)
            .map_err(invalid)?;
        wire.start += used;
        total += used;
        // Count interim 1xx responses against the same header budget.
        if total > BUFFER_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(response) = response {
            break response;
        }
        if used == 0 && !wire.fill()? {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    };
    let reader: Box<dyn Read + Send + Sync> = match head.proceed() {
        Some(RecvResponseResult::RecvBody(call))
            if response.status().as_u16() != 200
                && matches!(call.body_mode(), BodyMode::LengthDelimited(n) if n > MAX_ERROR_BODY_BYTES) =>
        {
            // Preserve the status without allocating or waiting for a body
            // that the client would discard. Use the protocol's chosen mode
            // so a stale Content-Length cannot override chunked framing.
            Box::new(io::empty())
        }
        Some(RecvResponseResult::RecvBody(call)) => Box::new(Body { wire, call }),
        Some(_) => Box::new(io::empty()),
        None => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(response.map(|()| reader))
}

pub(super) fn read_error_body(reader: impl Read) -> String {
    let mut bytes = Vec::new();
    if reader
        .take(MAX_ERROR_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_ERROR_BODY_BYTES
    {
        return String::new();
    }
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

struct Body {
    wire: Wire,
    call: Call<RecvBody>,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            self.wire.stop.check()?;
            let until_close = matches!(self.call.body_mode(), BodyMode::CloseDelimited);
            if !until_close && self.call.can_proceed() {
                return Ok(0);
            }
            let (used, n) = self
                .call
                .read(&self.wire.bytes[self.wire.start..self.wire.end], buf)
                .map_err(invalid)?;
            self.wire.start += used;
            if n > 0 {
                return Ok(n);
            }
            if used == 0 && !self.wire.fill()? {
                if until_close {
                    return Ok(0);
                }
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ApiError, Client, EventStream};
    use std::io::ErrorKind;
    use std::net::{Shutdown, TcpListener};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::thread::JoinHandle;
    use ureq_proto::parser::try_parse_request;

    const TIMEOUT: Duration = Duration::from_secs(3);
    const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nX-OpenO1-Event-Epoch: current\r\n\r\n";
    const PING: &[u8] = b"4\r\n:1\n\n\r\n";

    enum Step {
        Opened(Option<String>),
        Byte(u8),
        Eof,
        Failed(ApiError),
        ReadError(ErrorKind),
    }

    // Keep the server side open while asserting cancellation. Closing it
    // early would let an uninterruptible read pass the same test.
    struct Connection {
        peer: TcpStream,
        stop: Arc<StreamStop>,
        steps: Receiver<Step>,
        worker: JoinHandle<()>,
    }

    impl Connection {
        fn start(cursor: Option<u64>, epoch: Option<&'static str>) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(StreamStop::default());
            let reader_stop = stop.clone();
            let (tx, steps) = mpsc::channel();
            let worker = thread::spawn(move || {
                let client = Client::new(format!("http://{addr}"), "test-only".into());
                let mut stream = match client.open_events(cursor, epoch, &reader_stop) {
                    Ok(stream) => stream,
                    Err(e) => {
                        tx.send(Step::Failed(e)).unwrap();
                        return;
                    }
                };
                tx.send(Step::Opened(stream.epoch)).unwrap();
                let mut byte = [0];
                loop {
                    match stream.reader.read(&mut byte) {
                        Ok(0) => return tx.send(Step::Eof).unwrap(),
                        Ok(_) => tx.send(Step::Byte(byte[0])).unwrap(),
                        Err(e) => return tx.send(Step::ReadError(e.kind())).unwrap(),
                    }
                }
            });

            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + TIMEOUT;
            let mut peer = loop {
                match listener.accept() {
                    Ok((peer, _)) => break peer,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        assert!(!worker.is_finished() && Instant::now() < deadline);
                        thread::yield_now();
                    }
                    Err(e) => panic!("loopback accept failed: {e}"),
                }
            };
            peer.set_nonblocking(false).unwrap();
            peer.set_read_timeout(Some(TIMEOUT)).unwrap();
            peer.set_write_timeout(Some(TIMEOUT)).unwrap();
            let mut buf = [0; 2048];
            let mut used = 0;
            let request = loop {
                let n = peer.read(&mut buf[used..]).unwrap();
                assert!(n > 0);
                used += n;
                if let Some((_, req)) = try_parse_request::<16>(&buf[..used]).unwrap() {
                    break req;
                }
            };
            assert_eq!(request.method(), "GET");
            let mut path =
                "/v1/events?work_state_events=true&work_progress_events=true&work_swarm_events=true".to_owned();
            if let Some(seq) = cursor {
                path.push_str(&format!("&since_seq={seq}"));
            }
            assert!(request.uri().path_and_query().unwrap().as_str() == path);
            let headers = request.headers();
            assert!(headers["Authorization"] == "Bearer test-only");
            assert_eq!(headers["Accept"], "text/event-stream");
            assert_eq!(headers["Cache-Control"], "no-cache");
            let cursors: Vec<_> = headers.get_all("Last-Event-ID").iter().collect();
            assert_eq!(cursors.len(), usize::from(cursor.is_some()));
            if let Some(seq) = cursor {
                assert_eq!(cursors[0].to_str().unwrap(), seq.to_string());
            }
            let epochs: Vec<_> = headers.get_all("X-OpenO1-Event-Epoch").iter().collect();
            assert_eq!(epochs.len(), usize::from(cursor.and(epoch).is_some()));
            if let Some(value) = cursor.and(epoch) {
                assert_eq!(epochs[0].to_str().unwrap(), value);
            }
            Self {
                peer,
                stop,
                steps,
                worker,
            }
        }

        fn next(&self) -> Step {
            self.steps.recv_timeout(TIMEOUT).expect("reader stalled")
        }

        fn ping(&mut self) {
            for &byte in PING {
                self.peer.write_all(&[byte]).unwrap();
            }
            for &expected in b":1\n\n" {
                assert!(matches!(self.next(), Step::Byte(b) if b == expected));
            }
        }

        fn cancel(self, in_body: bool) {
            assert!(matches!(
                self.steps.recv_timeout(Duration::from_millis(40)),
                Err(RecvTimeoutError::Timeout)
            ));
            self.stop.cancel();
            self.stop.cancel();
            if in_body {
                assert!(matches!(
                    self.next(),
                    Step::ReadError(ErrorKind::ConnectionAborted)
                ));
            } else {
                assert!(matches!(self.next(), Step::Failed(ApiError::Transport(_))));
            }
            self.worker.join().unwrap();
            drop(self.peer);
        }
    }

    #[test]
    fn cancel_stalled_headers_and_body_without_stopping_replacement() {
        let mut headers = Connection::start(None, Some("stale"));
        headers.peer.write_all(b"HTTP/1.1 200 OK\r\nX-").unwrap();
        headers.cancel(false);

        let mut old = Connection::start(Some(0), None);
        old.peer.write_all(HEAD).unwrap();
        assert!(matches!(old.next(), Step::Opened(Some(epoch)) if epoch == "current"));
        old.ping();
        let mut live = Connection::start(Some(u64::MAX), Some("prior-run"));
        live.peer
            .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\n")
            .unwrap();
        for &byte in HEAD {
            live.peer.write_all(&[byte]).unwrap();
        }
        assert!(matches!(live.next(), Step::Opened(Some(epoch)) if epoch == "current"));
        old.cancel(true);
        live.ping();
        live.peer.write_all(b"0\r\n\r\n").unwrap();
        assert!(matches!(live.next(), Step::Eof));
        live.worker.join().unwrap();
    }

    #[test]
    fn eof_requires_exact_length_or_final_chunk_unless_close_delimited() {
        for (wire, complete) in [
            ("Content-Length: 1\r\n\r\nx", true),
            ("Content-Length: 2\r\n\r\nx", false),
            ("Transfer-Encoding: chunked\r\n\r\n1\r\nx\r\n", false),
            ("Connection: close\r\n\r\nx", true),
        ] {
            let mut stream = Connection::start(None, None);
            stream
                .peer
                .write_all(format!("HTTP/1.1 200 OK\r\n{wire}").as_bytes())
                .unwrap();
            stream.peer.shutdown(Shutdown::Write).unwrap();
            assert!(matches!(stream.next(), Step::Opened(None)));
            assert!(matches!(stream.next(), Step::Byte(b'x')));
            if complete {
                assert!(matches!(stream.next(), Step::Eof));
            } else {
                assert!(matches!(
                    stream.next(),
                    Step::ReadError(ErrorKind::UnexpectedEof)
                ));
            }
            stream.worker.join().unwrap();
        }
    }

    #[test]
    fn invalid_epochs_and_oversized_headers_are_rejected_before_open() {
        for header in [
            "X-OpenO1-Event-Epoch: bad epoch".to_string(),
            "X-OpenO1-Event-Epoch: a\r\nx-openo1-event-epoch: b".to_string(),
            format!("X-Ignored: {}", "x".repeat(BUFFER_BYTES)),
        ] {
            let mut stream = Connection::start(None, None);
            stream
                .peer
                .write_all(format!("HTTP/1.1 200 OK\r\n{header}\r\n\r\n").as_bytes())
                .unwrap();
            assert!(matches!(stream.next(), Step::Failed(ApiError::Decode(_))));
            stream.worker.join().unwrap();
        }
    }

    #[test]
    fn errors_keep_the_envelope_without_echoing_server_text_or_following_redirects() {
        let body = r#"{"error":{"code":"busy","message":"private","details":{"retry":1}}}"#;
        let mut stream = Connection::start(None, None);
        let response = format!(
            "HTTP/1.1 429 Busy\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.peer.write_all(response.as_bytes()).unwrap();
        let Step::Failed(error) = stream.next() else {
            panic!("expected an HTTP error")
        };
        assert!(
            matches!(&error, ApiError::Api { status:429, code, message, details }
            if code == "busy" && message == "private" && details["retry"] == 1)
        );
        assert_eq!(
            EventStream::connection_error(&error),
            "事件流连接失败（HTTP 429）"
        );
        stream.worker.join().unwrap();

        let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut stream = Connection::start(None, None);
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{}/v1/events\r\nContent-Length: 7\r\n\r\nprivate",
            other.local_addr().unwrap()
        );
        stream.peer.write_all(response.as_bytes()).unwrap();
        let Step::Failed(error) = stream.next() else {
            panic!("expected redirect rejection")
        };
        assert!(matches!(&error, ApiError::Http { status:302, body } if body == "private"));
        assert_eq!(
            EventStream::connection_error(&error),
            "事件流连接失败（HTTP 302）"
        );
        stream.worker.join().unwrap();
        other.set_nonblocking(true).unwrap();
        assert!(matches!(other.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
    }

    #[test]
    fn large_chunked_errors_cross_buffers_and_oversized_lengths_do_not_wait() {
        let mut stream = Connection::start(None, None);
        let size = BUFFER_BYTES * 3 + 11;
        let response =
            format!("HTTP/1.1 503 Busy\r\nTransfer-Encoding: chunked\r\n\r\n{size:x}\r\n");
        stream.peer.write_all(response.as_bytes()).unwrap();
        stream.peer.write_all(&vec![b'x'; size]).unwrap();
        stream.peer.write_all(b"\r\n0\r\n\r\n").unwrap();
        assert!(
            matches!(stream.next(), Step::Failed(ApiError::Http{status:503, body})
            if body.len() == size && body.bytes().all(|b| b == b'x'))
        );
        stream.worker.join().unwrap();

        let mut stream = Connection::start(None, None);
        let response = format!(
            "HTTP/1.1 503 Busy\r\nContent-Length: {}\r\n\r\n",
            MAX_ERROR_BODY_BYTES + 1
        );
        stream.peer.write_all(response.as_bytes()).unwrap();
        assert!(
            matches!(stream.next(), Step::Failed(ApiError::Http{status:503, body}) if body.is_empty())
        );
        stream.worker.join().unwrap();

        let mut stream = Connection::start(None, None);
        stream
            .peer
            .write_all(b"HTTP/1.1 401 Expired\r\nContent-Length: 42\r\n\r\npart")
            .unwrap();
        assert!(matches!(
            stream.steps.recv_timeout(Duration::from_millis(40)),
            Err(RecvTimeoutError::Timeout)
        ));
        stream.stop.cancel();
        assert!(
            matches!(stream.next(), Step::Failed(ApiError::Http{status:401, body}) if body.is_empty())
        );
        stream.worker.join().unwrap();
    }

    #[test]
    fn precancel_and_invalid_input_do_not_dial() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(StreamStop::default());
        stop.cancel();
        let client = Client::new(format!("http://{addr}"), "test-only".into());
        assert!(matches!(
            client.open_events(None, None, &stop),
            Err(ApiError::Transport(_))
        ));
        let stop = Arc::new(StreamStop::default());
        assert!(matches!(
            client.open_events(Some(1), Some("bad epoch"), &stop),
            Err(ApiError::Invalid(_))
        ));
        for url in [
            format!("http://localhost:{}/v1/events", addr.port()),
            format!("http://127.0.0.2:{}/v1/events", addr.port()),
            format!("http://name@{addr}/v1/events"),
            format!("https://{addr}/v1/events"),
            format!("http://{addr}/v1/other"),
            "http://127.0.0.1:0/v1/events".to_string(),
        ] {
            let req = Request::get(url).body(()).unwrap();
            assert!(matches!(open(req, &stop), Err(e) if e.kind() == ErrorKind::InvalidInput));
        }
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(listener.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
        assert!(log::STATIC_MAX_LEVEL <= log::LevelFilter::Info);
    }
}
