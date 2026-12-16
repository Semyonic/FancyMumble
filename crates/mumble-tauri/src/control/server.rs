//! Socket side of the control channel. One thread per connection; events go
//! out through a queue so an emitting thread never waits on a slow client.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tracing::warn;

use super::protocol::{err_line, ok_line, parse_line, Incoming, Request};

/// A stalled client is dropped after this long instead of blocking writes.
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// What the server needs from the app.
pub(crate) trait Handler: Send + Sync + 'static {
    /// A legacy action word (`mute`, `deafen`, `disconnect`).
    fn legacy(&self, word: &str);
    /// Any JSON request except `subscribe`, which the server handles.
    fn request(&self, req: Request) -> Result<Value, String>;
}

type Writer = Arc<Mutex<UnixStream>>;

/// Connections that sent `subscribe`.
#[derive(Debug, Clone)]
pub(crate) struct Subscribers {
    writers: Arc<Mutex<Vec<Writer>>>,
    queue: mpsc::Sender<String>,
}

impl Subscribers {
    /// Start the writer thread that delivers queued event lines.
    pub(crate) fn new() -> Self {
        let writers: Arc<Mutex<Vec<Writer>>> = Arc::default();
        let (queue, lines) = mpsc::channel::<String>();
        let targets = Arc::clone(&writers);
        let spawned = std::thread::Builder::new()
            .name("control-events".into())
            .spawn(move || {
                for line in lines {
                    if let Ok(mut subs) = targets.lock() {
                        subs.retain(|w| write_line(w, &line));
                    }
                }
            });
        if let Err(e) = spawned {
            warn!("control: event thread failed to start: {e}");
        }
        Self { writers, queue }
    }

    /// Queue one event line for every subscriber; subscribers whose write
    /// fails are dropped. Never blocks the caller.
    pub(crate) fn broadcast(&self, line: &str) {
        let _ = self.queue.send(line.to_owned());
    }

    fn add(&self, writer: &Writer) {
        if let Ok(mut subs) = self.writers.lock() {
            subs.push(Arc::clone(writer));
        }
    }

    fn remove(&self, writer: &Writer) {
        if let Ok(mut subs) = self.writers.lock() {
            subs.retain(|w| !Arc::ptr_eq(w, writer));
        }
    }
}

fn write_line(writer: &Writer, line: &str) -> bool {
    writer
        .lock()
        .map(|mut s| s.write_all(line.as_bytes()).is_ok())
        .unwrap_or(false)
}

/// Accept connections on a background thread until the listener fails.
pub(crate) fn serve(
    listener: UnixListener,
    handler: Arc<dyn Handler>,
    subs: Subscribers,
) -> std::io::Result<()> {
    let _accept = std::thread::Builder::new()
        .name("control-accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        warn!("control: accept failed, listener stops: {e}");
                        break;
                    }
                };
                let handler = Arc::clone(&handler);
                let subs = subs.clone();
                let spawned = std::thread::Builder::new()
                    .name("control-conn".into())
                    .spawn(move || handle_connection(stream, handler.as_ref(), &subs));
                if let Err(e) = spawned {
                    warn!("control: connection thread failed to start: {e}");
                }
            }
        })?;
    Ok(())
}

/// A legacy word is honoured only as the first line and ends the connection;
/// otherwise every line is a JSON request answered in order until EOF.
fn handle_connection(stream: UnixStream, handler: &dyn Handler, subs: &Subscribers) {
    if let Err(e) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
        warn!("control: set_write_timeout failed: {e}");
    }
    let writer: Writer = match stream.try_clone() {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(e) => {
            warn!("control: try_clone failed: {e}");
            return;
        }
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) if line.trim().is_empty() => continue,
            Ok(_) => {}
        }
        let reply = match parse_line(&line) {
            Incoming::Legacy(word) => {
                if first {
                    handler.legacy(&word);
                }
                break;
            }
            Incoming::Request { id, req: Request::Subscribe } => {
                subs.add(&writer);
                ok_line(id, json!({}))
            }
            Incoming::Request { id, req } => match handler.request(req) {
                Ok(result) => ok_line(id, result),
                Err(e) => err_line(id, &e),
            },
            Incoming::Invalid { id, error } => err_line(id, &error),
        };
        first = false;
        if !write_line(&writer, &reply) {
            break;
        }
    }
    subs.remove(&writer);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unwrap is acceptable in test code")]
mod tests {
    use super::*;
    use crate::control::protocol::Request;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Debug, Default)]
    struct Fake {
        words: Mutex<Vec<String>>,
    }

    impl Handler for Fake {
        fn legacy(&self, word: &str) {
            self.words.lock().unwrap().push(word.to_string());
        }
        fn request(&self, req: Request) -> Result<Value, String> {
            match req {
                Request::Hello => Ok(json!({ "protocol": 1 })),
                _ => Err("unsupported".into()),
            }
        }
    }

    fn start() -> (tempfile::TempDir, PathBuf, Arc<Fake>, Subscribers) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let fake = Arc::new(Fake::default());
        let subs = Subscribers::new();
        serve(listener, fake.clone(), subs.clone()).unwrap();
        (dir, path, fake, subs)
    }

    fn client(path: &Path) -> (UnixStream, BufReader<UnixStream>) {
        let stream = UnixStream::connect(path).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        (stream, reader)
    }

    fn read_json(reader: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        let _ = reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn wait_until(cond: impl Fn() -> bool) {
        for _ in 0..100 {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("condition not met within 2 s");
    }

    #[test]
    fn legacy_word_without_newline_reaches_handler() {
        let (_dir, path, fake, _subs) = start();
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"mute").unwrap();
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        wait_until(|| fake.words.lock().unwrap().as_slice() == ["mute"]);
    }

    #[test]
    fn json_requests_get_replies_with_their_ids() {
        let (_dir, path, _fake, _subs) = start();
        let (mut stream, mut reader) = client(&path);
        stream.write_all(b"{\"id\":5,\"cmd\":\"hello\"}\n").unwrap();
        assert_eq!(read_json(&mut reader), json!({"id": 5, "ok": true, "result": {"protocol": 1}}));
        stream.write_all(b"{\"id\":6,\"cmd\":\"snapshot\"}\n").unwrap();
        assert_eq!(read_json(&mut reader), json!({"id": 6, "ok": false, "error": "unsupported"}));
    }

    #[test]
    fn invalid_request_gets_error_reply() {
        let (_dir, path, _fake, _subs) = start();
        let (mut stream, mut reader) = client(&path);
        stream.write_all(b"{\"id\":3,\"cmd\":\"nope\"}\n").unwrap();
        let reply = read_json(&mut reader);
        assert_eq!(reply["id"], json!(3));
        assert_eq!(reply["ok"], json!(false));
    }

    #[test]
    fn subscriber_receives_broadcast() {
        let (_dir, path, _fake, subs) = start();
        let (mut stream, mut reader) = client(&path);
        stream.write_all(b"{\"id\":1,\"cmd\":\"subscribe\"}\n").unwrap();
        assert_eq!(read_json(&mut reader)["ok"], json!(true));
        subs.broadcast("{\"event\":\"x\",\"data\":null}\n");
        assert_eq!(read_json(&mut reader), json!({"event": "x", "data": null}));
    }

    #[test]
    fn closed_subscriber_does_not_break_live_one() {
        let (_dir, path, _fake, subs) = start();
        let (mut dead, mut dead_reader) = client(&path);
        dead.write_all(b"{\"id\":1,\"cmd\":\"subscribe\"}\n").unwrap();
        let _ = read_json(&mut dead_reader);
        drop(dead_reader);
        drop(dead);
        let (mut live, mut live_reader) = client(&path);
        live.write_all(b"{\"id\":2,\"cmd\":\"subscribe\"}\n").unwrap();
        let _ = read_json(&mut live_reader);
        subs.broadcast("{\"event\":\"a\",\"data\":1}\n");
        subs.broadcast("{\"event\":\"b\",\"data\":2}\n");
        assert_eq!(read_json(&mut live_reader)["event"], json!("a"));
        assert_eq!(read_json(&mut live_reader)["event"], json!("b"));
    }
}
