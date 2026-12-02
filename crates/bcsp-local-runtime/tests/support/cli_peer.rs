//! Loopback test peer that can withhold a particular response after the real
//! local authority has handled it. Each accepted connection has an I/O deadline.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub struct Peer {
    pub url: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Peer {
    pub fn new(
        authority: String,
        reply: impl Fn(&str, &[u8]) -> bool + Send + Sync + 'static,
        socket: impl Fn(TcpStream) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let url = format!("http://{address}/");
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let socket = Arc::new(socket);
        let worker = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(40);
            let mut upgrades = Vec::new();
            while !done.load(Ordering::Acquire) && Instant::now() < until {
                let (mut client, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(3));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                client.set_nonblocking(false).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                client
                    .set_write_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut first = [0; 512];
                let incoming = Instant::now() + Duration::from_secs(4);
                let ws = loop {
                    let n = client.peek(&mut first).unwrap();
                    if n == 0 || first[..n].contains(&b'\n') {
                        break first[..n].starts_with(b"GET /api/v1/watch?");
                    }
                    assert!(Instant::now() < incoming);
                    thread::sleep(Duration::from_millis(1));
                };
                if ws {
                    let socket = socket.clone();
                    upgrades.push(thread::spawn(move || socket(client)));
                    continue;
                }
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut byte).unwrap() == 0 {
                        break;
                    }
                    head.push(byte[0]);
                    assert!(head.len() < 65536);
                }
                if head.is_empty() {
                    continue;
                }
                let head = String::from_utf8(head).unwrap();
                let size = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .map_or(0, |v| v.parse().unwrap());
                let mut body = vec![0; size];
                client.read_exact(&mut body).unwrap();
                let mut backend = TcpStream::connect(&authority).unwrap();
                backend
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                backend
                    .set_write_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                backend
                    .write_all(head.replace(&address, &authority).as_bytes())
                    .unwrap();
                backend.write_all(&body).unwrap();
                let mut result = Vec::new();
                backend.read_to_end(&mut result).unwrap();
                if reply(head.lines().next().unwrap(), &body) {
                    let _ = client.write_all(&result);
                }
            }
            for upgrade in upgrades {
                join(upgrade);
            }
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}
fn join(worker: thread::JoinHandle<()>) {
    let until = Instant::now() + Duration::from_secs(8);
    while !worker.is_finished() {
        assert!(Instant::now() < until, "loopback peer did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().unwrap();
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            join(worker);
        }
    }
}

pub fn accept_watch(stream: TcpStream) -> tungstenite::WebSocket<TcpStream> {
    use tungstenite::handshake::server::{Request, Response};
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite sets the server callback error type"
    )]
    let upgrade = |_: &Request, mut response: Response| {
        response
            .headers_mut()
            .insert("sec-websocket-protocol", "bcsp.v1".parse().unwrap());
        Ok(response)
    };
    tungstenite::accept_hdr(stream, upgrade).unwrap()
}
