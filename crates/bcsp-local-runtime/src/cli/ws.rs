use bcsp_contracts::{
    SystemTraceIdSource, TraceId, TraceIdSource, WatchClientCommandV1, WatchServerEventV1,
    WsClientEnvelope, WsServerEnvelope, decode_versioned_envelope_json,
};
use serde::Serialize;
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Error, HandshakeError, Message, WebSocket, client::IntoClientRequest};

use super::{
    discover::LiveInstance,
    output::{CliError, CliErrorCode},
};

pub(super) const POLL: Duration = Duration::from_millis(100);
pub(super) const SILENCE: Duration = Duration::from_secs(25);

pub(super) enum Frame {
    Event(Box<WatchServerEventV1>),
    Ready(TraceId),
    Receipt(TraceId, Option<String>, Vec<WatchServerEventV1>),
    Pong(Vec<u8>),
    Activity,
    Idle,
}

pub(super) struct Socket {
    ws: WebSocket<TcpStream>,
    pub last_frame: Instant,
    pub received_at: time::OffsetDateTime,
    deadline: Instant,
}

fn lost() -> CliError {
    // Handshake errors may contain the request URI, including the session.
    CliError::cli(
        CliErrorCode::WaitInterrupted,
        "The watch connection closed or failed.",
    )
}

impl Socket {
    pub fn connect(
        instance: &LiveInstance,
        deadline: Instant,
        progress: &super::Progress<'_>,
    ) -> Result<Self, CliError> {
        let until = deadline.min(Instant::now() + Duration::from_secs(3));
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(lost());
        }
        let stream = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, instance.port())),
            remaining,
        )
        .map_err(|_| lost())?;
        stream.set_nonblocking(true).map_err(|_| lost())?;
        stream.set_nodelay(true).map_err(|_| lost())?;
        let nonce = instance.nonce().ok_or_else(lost)?;
        let mut request = format!(
            "ws://127.0.0.1:{}/api/v1/watch?session={nonce}",
            instance.port()
        )
        .into_client_request()
        .map_err(|_| lost())?;
        request
            .headers_mut()
            .insert("Origin", instance.origin().parse().map_err(|_| lost())?);
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "bcsp.v1".parse().unwrap());
        let mut handshake = tungstenite::client(request, stream);
        loop {
            progress.check_cancelled()?;
            match handshake {
                Ok((ws, response))
                    if response
                        .headers()
                        .get("sec-websocket-protocol")
                        .is_some_and(|p| p == "bcsp.v1") =>
                {
                    return Self::after_handshake(ws, until, deadline, Instant::now());
                }
                Err(HandshakeError::Interrupted(mid)) if Instant::now() < until => {
                    thread::sleep(
                        Duration::from_millis(5)
                            .min(until.saturating_duration_since(Instant::now())),
                    );
                    if Instant::now() >= until {
                        return Err(lost());
                    }
                    handshake = mid.handshake();
                }
                _ => return Err(lost()),
            }
        }
    }

    fn after_handshake(
        mut ws: WebSocket<TcpStream>,
        until: Instant,
        deadline: Instant,
        completed: Instant,
    ) -> Result<Self, CliError> {
        if completed >= until.min(deadline) {
            let _ = ws.close(None);
            return Err(lost());
        }
        Ok(Self {
            ws,
            last_frame: completed,
            received_at: time::OffsetDateTime::now_utc(),
            deadline,
        })
    }

    fn send(&mut self, message: Message) -> Result<(), CliError> {
        match self.ws.send(message) {
            Ok(()) => Ok(()),
            // tungstenite retains the frame. A later flush resumes the write.
            Err(Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            Err(_) => Err(lost()),
        }
    }

    pub fn command(&mut self, id: TraceId, cmd: impl Serialize) -> Result<(), CliError> {
        let envelope =
            serde_json::to_string(&WsClientEnvelope::new(id, cmd)).map_err(|_| lost())?;
        self.send(Message::text(envelope))
    }

    pub fn barrier(&mut self, id: TraceId) -> Result<(), CliError> {
        self.send(Message::Ping(id.to_string().into_bytes().into()))
    }

    pub fn poll(&mut self) -> Result<Frame, CliError> {
        match self.ws.flush() {
            Ok(()) => (),
            Err(Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => (),
            Err(_) => return Err(lost()),
        }
        let message = match self.ws.read() {
            Ok(m) => m,
            Err(Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => return Ok(Frame::Idle),
            Err(_) => return Err(lost()),
        };
        self.last_frame = Instant::now();
        self.received_at = time::OffsetDateTime::now_utc();
        Ok(match message {
            Message::Text(text) => {
                if let Ok(envelope) = decode_versioned_envelope_json::<
                    WsServerEnvelope<WatchServerEventV1>,
                >(text.as_bytes())
                {
                    if let WatchServerEventV1::Ping { sequence } = envelope.payload() {
                        self.command(
                            SystemTraceIdSource.next_trace_id(),
                            WatchClientCommandV1::HeartbeatAck {
                                sequence: *sequence,
                            },
                        )?;
                    }
                    Frame::Event(Box::new(envelope.into_payload()))
                } else {
                    #[derive(serde::Deserialize)]
                    #[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
                    enum Reply {
                        ReceiptReady,
                        CommandReceipt {
                            error: Option<String>,
                            events: Vec<WatchServerEventV1>,
                        },
                    }
                    let reply =
                        decode_versioned_envelope_json::<WsServerEnvelope<Reply>>(text.as_bytes())
                            .map_err(|_| {
                                CliError::cli(
                                    CliErrorCode::ResponseMalformed,
                                    "The watch event could not be decoded.",
                                )
                            })?;
                    let id = reply.message_id();
                    match reply.into_payload() {
                        Reply::ReceiptReady => Frame::Ready(id),
                        Reply::CommandReceipt { error, events } => {
                            Frame::Receipt(id, error, events)
                        }
                    }
                }
            }
            Message::Close(_) => return Err(lost()),
            Message::Pong(data) => Frame::Pong(data.to_vec()),
            _ => Frame::Activity,
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = self.ws.close(None);
        let until = self.deadline.min(Instant::now() + POLL);
        while let Err(Error::Io(error)) = self.ws.flush() {
            if error.kind() != ErrorKind::WouldBlock || Instant::now() >= until {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::protocol::Role;

    #[test]
    fn an_upgrade_must_complete_strictly_before_the_deadline() {
        for offset in [-1, 0, 1] {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let client =
                TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
                    .unwrap();
            let until = Instant::now() + Duration::from_secs(2);
            let peer = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < until => {
                        thread::yield_now()
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            client.set_nonblocking(true).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let ws = WebSocket::from_raw_socket(client, Role::Client, None);
            let mut peer = WebSocket::from_raw_socket(peer, Role::Server, None);
            let completed = match offset {
                -1 => until - Duration::from_nanos(1),
                0 => until,
                _ => until + Duration::from_nanos(1),
            };
            let socket = Socket::after_handshake(ws, until, until, completed);
            assert_eq!(socket.is_ok(), offset < 0);
            drop(socket);
            assert!(matches!(peer.read(), Ok(Message::Close(_))));
        }
    }
}
