//! A blocking HTTP/1.1 client for the instance on 127.0.0.1.
//!
//! One connection per request, `Connection: close`, no proxy: the instance is
//! on this machine and nothing between the two may see the session. A request
//! carries exactly what the host's admission asks of it -- the exact Host on
//! every request, and the Origin and the session nonce only on a request that
//! changes state -- so the nonce never travels further than it must.
//!
//! [`InstanceClient`] adds the rules a command needs on top: a short retry
//! when the instance is busy, waiting while course data is not ready, and
//! finding the instance again once when it seems to have changed.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use bcsp_contracts::{
    ApiErrorCode, HttpSuccessEnvelope, StableErrorCode, TraceId, TypedApiErrorEnvelope,
};
use serde::de::DeserializeOwned;

use super::Progress;
use super::discover::{LiveInstance, Nonce, Reach};
use super::output::{CliError, CliErrorCode, ErrorCode};
use crate::LocalApiErrorCode;

/// The bootstrap read, which an instance from before the instance route
/// hands its session out through.
const LOCAL_BOOTSTRAP_PATH: &str = "/api/v1/local/bootstrap";

/// The largest response body the client reads.
pub(crate) const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
/// The largest status line and header block the client reads.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Loopback either accepts at once or not at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// The waits before each of the three repeats of a busy request.
const BUSY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// How often a request is repeated while data is not ready.
pub(crate) const NOT_READY_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Method {
    Get,
    Post,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the watch commands of a later phase")
    )]
    Put,
}

impl Method {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }

    /// Whether the host treats the request as a state change, which needs
    /// the Origin and the session.
    const fn changes_state(self) -> bool {
        !matches!(self, Self::Get)
    }
}

/// One request, before the nonce of the instance it goes to is known.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    method: Method,
    path: String,
    body: Vec<u8>,
}

impl Request {
    pub(crate) fn get(path: impl Into<String>) -> Self {
        Self {
            method: Method::Get,
            path: path.into(),
            body: Vec::new(),
        }
    }

    pub(crate) fn post(path: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            method: Method::Post,
            path: path.into(),
            body,
        }
    }

    /// A POST whose body is the request envelope around `payload`.
    pub(crate) fn post_json<T: serde::Serialize>(
        path: impl Into<String>,
        payload: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::post(
            path,
            serde_json::to_vec(&bcsp_contracts::HttpRequestEnvelope::new(payload))?,
        ))
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// The bytes on the wire. `nonce` is written only on a request that
    /// changes state, whatever the caller passes.
    fn encode(&self, port: u16, nonce: Option<&str>) -> Vec<u8> {
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n",
            self.method.as_str(),
            self.path
        );
        if self.method.changes_state() {
            head.push_str(&format!("Origin: http://127.0.0.1:{port}\r\n"));
            if let Some(nonce) = nonce {
                head.push_str(&format!("x-bcsp-session: {nonce}\r\n"));
            }
            head.push_str("Content-Type: application/json\r\n");
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        if self.method.changes_state() {
            bytes.extend_from_slice(&self.body);
        }
        bytes
    }
}

/// An answer, whatever its status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Response {
    pub(crate) status: u16,
    headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    const fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }
}

/// Why no answer arrived.
#[derive(Debug)]
pub(crate) enum TransportError {
    /// Nothing accepted the connection, or it was reset or broken.
    Connection(io::Error),
    /// The time allowed ran out before the answer was complete.
    TimedOut,
    /// The connection closed before the answer was complete.
    Truncated,
    /// The answer is not HTTP/1.1 as this client reads it.
    Malformed(&'static str),
    /// The body is longer than [`MAX_RESPONSE_BODY_BYTES`].
    TooLarge,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(error) => write!(formatter, "the connection failed: {error}"),
            Self::TimedOut => formatter.write_str("no complete answer arrived in time"),
            Self::Truncated => formatter.write_str("the connection closed before the answer ended"),
            Self::Malformed(what) => write!(formatter, "the answer is not valid HTTP: {what}"),
            Self::TooLarge => write!(
                formatter,
                "the answer is longer than {MAX_RESPONSE_BODY_BYTES} bytes"
            ),
        }
    }
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

/// Sends `request` to the instance on `port` and reads its answer, all
/// before `deadline`.
pub(crate) fn exchange(
    port: u16,
    request: &Request,
    nonce: Option<&str>,
    deadline: Instant,
) -> Result<Response, TransportError> {
    let address = SocketAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let first = remaining(deadline).ok_or(TransportError::TimedOut)?;
    let mut stream = TcpStream::connect_timeout(&address, first.min(CONNECT_TIMEOUT))
        .map_err(TransportError::Connection)?;
    let write_time = remaining(deadline).ok_or(TransportError::TimedOut)?;
    stream
        .set_write_timeout(Some(write_time))
        .map_err(TransportError::Connection)?;
    stream
        .write_all(&request.encode(port, nonce))
        .and_then(|()| stream.flush())
        .map_err(classify)?;
    read_response(DeadlineReader { stream, deadline }, MAX_RESPONSE_BODY_BYTES)
}

/// A socket whose every read waits only as long as the deadline allows.
struct DeadlineReader {
    stream: TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = remaining(self.deadline)
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "deadline passed"))?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buffer)
    }
}

fn classify(error: io::Error) -> TransportError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TransportError::TimedOut,
        io::ErrorKind::UnexpectedEof => TransportError::Truncated,
        _ => TransportError::Connection(error),
    }
}

/// Reads one answer: the head, then exactly the body its headers announce.
pub(crate) fn read_response<R: Read>(reader: R, limit: usize) -> Result<Response, TransportError> {
    let mut input = Buffered::new(reader);
    let head = input.read_head()?;
    let head =
        std::str::from_utf8(&head).map_err(|_| TransportError::Malformed("head is not text"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(TransportError::Malformed("status line"));
    }
    let status = parts
        .next()
        .filter(|code| code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(TransportError::Malformed("status code"))?;
    let mut headers = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or(TransportError::Malformed("header line"))?;
        if name.is_empty() || name.contains(' ') {
            return Err(TransportError::Malformed("header name"));
        }
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    let response = |body| Response {
        status,
        headers: headers.clone(),
        body,
    };
    if (100..200).contains(&status) || status == 204 || status == 304 {
        return Ok(response(Vec::new()));
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    if header("transfer-encoding").is_some_and(|value| {
        value
            .rsplit(',')
            .next()
            .is_some_and(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
    }) {
        return Ok(response(input.read_chunked(limit)?));
    }
    if let Some(length) = header("content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| TransportError::Malformed("content-length"))?;
        if length > limit {
            return Err(TransportError::TooLarge);
        }
        return Ok(response(input.read_exact_bytes(length)?));
    }
    Ok(response(input.read_to_end(limit)?))
}

/// A reader with the few buffered operations HTTP/1.1 needs.
struct Buffered<R> {
    reader: R,
    buffer: Vec<u8>,
    start: usize,
    eof: bool,
}

impl<R: Read> Buffered<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            start: 0,
            eof: false,
        }
    }

    fn pending(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    /// Reads more into the buffer; `false` at the end of the stream.
    fn fill(&mut self) -> Result<bool, TransportError> {
        if self.eof {
            return Ok(false);
        }
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        let mut chunk = [0_u8; 16 * 1024];
        loop {
            match self.reader.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(false);
                }
                Ok(count) => {
                    self.buffer.extend_from_slice(&chunk[..count]);
                    return Ok(true);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(classify(error)),
            }
        }
    }

    fn read_head(&mut self) -> Result<Vec<u8>, TransportError> {
        loop {
            if let Some(end) = self
                .pending()
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                let head = self.pending()[..end].to_vec();
                self.start += end + 4;
                return Ok(head);
            }
            if self.pending().len() > MAX_HEAD_BYTES {
                return Err(TransportError::Malformed("head too long"));
            }
            if !self.fill()? {
                return Err(TransportError::Truncated);
            }
        }
    }

    fn read_line(&mut self) -> Result<Vec<u8>, TransportError> {
        loop {
            if let Some(end) = self
                .pending()
                .windows(2)
                .position(|window| window == b"\r\n")
            {
                let line = self.pending()[..end].to_vec();
                self.start += end + 2;
                return Ok(line);
            }
            if self.pending().len() > MAX_HEAD_BYTES {
                return Err(TransportError::Malformed("line too long"));
            }
            if !self.fill()? {
                return Err(TransportError::Truncated);
            }
        }
    }

    fn read_exact_bytes(&mut self, length: usize) -> Result<Vec<u8>, TransportError> {
        while self.pending().len() < length {
            if !self.fill()? {
                return Err(TransportError::Truncated);
            }
        }
        let bytes = self.pending()[..length].to_vec();
        self.start += length;
        Ok(bytes)
    }

    fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, TransportError> {
        while self.fill()? {
            if self.pending().len() > limit {
                return Err(TransportError::TooLarge);
            }
        }
        if self.pending().len() > limit {
            return Err(TransportError::TooLarge);
        }
        let bytes = self.pending().to_vec();
        self.start = self.buffer.len();
        Ok(bytes)
    }

    fn read_chunked(&mut self, limit: usize) -> Result<Vec<u8>, TransportError> {
        let mut body = Vec::new();
        loop {
            let line = self.read_line()?;
            let line =
                std::str::from_utf8(&line).map_err(|_| TransportError::Malformed("chunk size"))?;
            let size_text = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| TransportError::Malformed("chunk size"))?;
            if size == 0 {
                // Trailer fields, if any, end with an empty line.
                while !self.read_line()?.is_empty() {}
                return Ok(body);
            }
            if size > limit.saturating_sub(body.len()) {
                return Err(TransportError::TooLarge);
            }
            body.extend_from_slice(&self.read_exact_bytes(size)?);
            if !self.read_line()?.is_empty() {
                return Err(TransportError::Malformed("chunk terminator"));
            }
        }
    }
}

/// Decodes an instance's error answer to `path`.
///
/// The host answers its own refusals -- 403, 413 and 421 -- from the shared
/// set; a local route answers from the local set, a product route from the
/// shared one. The three codes the sets share have the same spelling, so the
/// set is chosen from where the answer came from rather than guessed from
/// the code.
pub(crate) fn server_error(path: &str, response: &Response) -> CliError {
    let local_first =
        path.starts_with("/api/v1/local/") && !matches!(response.status, 403 | 413 | 421);
    let decoded = if local_first {
        decode_error::<LocalApiErrorCode>(&response.body, ErrorCode::Local)
            .or_else(|| decode_error::<ApiErrorCode>(&response.body, ErrorCode::Shared))
    } else {
        decode_error::<ApiErrorCode>(&response.body, ErrorCode::Shared)
            .or_else(|| decode_error::<LocalApiErrorCode>(&response.body, ErrorCode::Local))
    };
    match decoded {
        Some((code, trace_id, details)) => {
            CliError::server(code, response.status, trace_id, &details)
        }
        None => CliError::cli(
            CliErrorCode::ResponseMalformed,
            format!(
                "the instance answered HTTP {} to {path} with a body that is not an error envelope",
                response.status
            ),
        )
        .with_http_status(response.status),
    }
}

fn decode_error<C>(
    body: &[u8],
    wrap: fn(C) -> ErrorCode,
) -> Option<(ErrorCode, TraceId, Vec<bcsp_contracts::ApiErrorDetail>)>
where
    C: StableErrorCode + DeserializeOwned,
{
    let envelope: TypedApiErrorEnvelope<C> = serde_json::from_slice(body).ok()?;
    let error = envelope.error();
    Some((
        wrap(error.code()),
        error.trace_id(),
        error.details().to_vec(),
    ))
}

/// Decodes the `data` of a success answer as `T`.
pub(crate) fn success_data<T: DeserializeOwned>(
    path: &str,
    response: &Response,
) -> Result<T, CliError> {
    serde_json::from_slice::<HttpSuccessEnvelope<T>>(&response.body)
        .map(HttpSuccessEnvelope::into_data)
        .map_err(|error| {
            CliError::cli(
                CliErrorCode::ResponseMalformed,
                format!("the answer to {path} could not be decoded: {error}"),
            )
            .with_http_status(response.status)
        })
}

/// What may be repeated, and for how long.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryPolicy {
    /// How long to keep repeating while data is not ready. Zero repeats
    /// nothing.
    pub(crate) wait_ready: Duration,
    /// Whether the request may be sent again after the connection failed
    /// with the request already on its way. True for anything that changes
    /// nothing, and for a request whose second arrival changes nothing more.
    pub(crate) resend_after_transport_failure: bool,
    /// Whether a request repeated after the instance was found again goes
    /// only to the instance it was first sent to. True for a request checked
    /// against that instance before it was sent, such as the exit request
    /// after the page check: when another instance has taken the package in
    /// between, the request is not repeated and the command gets
    /// INSTANCE_EXITED. A read can go to whichever instance serves the
    /// package.
    pub(crate) same_instance_only: bool,
}

/// The kind of 503 an answer is, for the repeat rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Unavailable {
    /// Storage or the prepared snapshot is momentarily held.
    Busy,
    /// Course or search data is still being prepared.
    NotReady,
    Other,
}

fn unavailable_kind(error: &CliError) -> Unavailable {
    match error.code() {
        ErrorCode::Local(LocalApiErrorCode::StorageBusy)
        | ErrorCode::Shared(ApiErrorCode::UpstreamUnavailable) => Unavailable::Busy,
        ErrorCode::Shared(ApiErrorCode::SearchDataNotReady | ApiErrorCode::CatalogNotReady) => {
            Unavailable::NotReady
        }
        _ => Unavailable::Other,
    }
}

/// Requests to one running instance, with the command's repeat rules.
pub(crate) struct InstanceClient<'reach, 'package> {
    reach: &'reach mut Reach<'package>,
    instance: LiveInstance,
}

impl<'reach, 'package> InstanceClient<'reach, 'package> {
    pub(crate) fn new(reach: &'reach mut Reach<'package>, instance: LiveInstance) -> Self {
        Self { reach, instance }
    }

    pub(crate) fn into_instance(self) -> LiveInstance {
        self.instance
    }

    /// Sends `request` and returns a success answer.
    ///
    /// - 503 STORAGE_BUSY or UPSTREAM_UNAVAILABLE: repeated up to three
    ///   times, after 1, 2 and 4 seconds.
    /// - 503 SEARCH_DATA_NOT_READY or CATALOG_NOT_READY: repeated every 2
    ///   seconds for `policy.wait_ready`.
    /// - 403 or 421, or a connection that failed: the instance is found
    ///   again, with its session, and the request sent once more -- with
    ///   `policy.same_instance_only`, only when it is the same instance.
    ///
    /// The command's deadline bounds all of it; when it passes, the error of
    /// the moment is returned with `retryAfterSeconds`.
    pub(crate) fn send(
        &mut self,
        request: &Request,
        policy: RetryPolicy,
        progress: &mut Progress<'_>,
    ) -> Result<Response, CliError> {
        let deadline = self.reach.deadline();
        let ready_deadline = (Instant::now() + policy.wait_ready).min(deadline);
        let mut busy_retries = 0_usize;
        let mut found_again = false;
        loop {
            if request.method.changes_state() && self.instance.nonce().is_none() {
                self.fetch_session(policy, progress)?;
            }
            let attempt = exchange(
                self.instance.port(),
                request,
                self.instance.nonce(),
                deadline,
            );
            let error = match attempt {
                Ok(response) if response.is_success() => return Ok(response),
                Ok(response) if matches!(response.status, 403 | 421) && !found_again => {
                    found_again = true;
                    progress.note(format_args!(
                        "the instance refused the request with HTTP {}; finding it again",
                        response.status
                    ));
                    self.instance = self.find_again(policy, progress)?;
                    continue;
                }
                Ok(response) => server_error(request.path(), &response),
                Err(TransportError::Connection(_) | TransportError::Truncated)
                    if !found_again && policy.resend_after_transport_failure =>
                {
                    found_again = true;
                    progress.note(format_args!(
                        "the connection to the instance failed; finding it again"
                    ));
                    self.instance = self.find_again(policy, progress)?;
                    continue;
                }
                Err(TransportError::TimedOut) => {
                    return Err(CliError::cli(
                        CliErrorCode::InstanceUnreachable,
                        format!("{} did not answer within --timeout", request.path()),
                    )
                    .with_retry_after(2));
                }
                Err(error @ (TransportError::Malformed(_) | TransportError::TooLarge)) => {
                    return Err(CliError::cli(
                        CliErrorCode::ResponseMalformed,
                        format!("the answer to {} was refused: {error}", request.path()),
                    ));
                }
                Err(error) => {
                    return Err(CliError::cli(
                        CliErrorCode::InstanceUnreachable,
                        format!("{} failed: {error}", request.path()),
                    )
                    .with_retry_after(2));
                }
            };
            let (delay, until) = match unavailable_kind(&error) {
                Unavailable::Busy if busy_retries < BUSY_RETRY_DELAYS.len() => {
                    busy_retries += 1;
                    (BUSY_RETRY_DELAYS[busy_retries - 1], deadline)
                }
                Unavailable::Busy => return Err(error.with_retry_after(4)),
                Unavailable::NotReady => (NOT_READY_INTERVAL, ready_deadline),
                Unavailable::Other => return Err(error),
            };
            if Instant::now() + delay > until {
                let seconds = u32::try_from(delay.as_secs()).unwrap_or(u32::MAX);
                return Err(error.with_retry_after(seconds));
            }
            progress.note(format_args!(
                "the instance answered {}; asking again in {} s",
                error.code_name(),
                delay.as_secs()
            ));
            thread::sleep(delay);
        }
    }

    /// The instance found again after a request to it failed. Under
    /// `policy.same_instance_only` a different instance is not taken: the
    /// one the request was for has exited, which is INSTANCE_EXITED.
    fn find_again(
        &mut self,
        policy: RetryPolicy,
        progress: &mut Progress<'_>,
    ) -> Result<LiveInstance, CliError> {
        let found = self.reach.find_again(progress)?;
        if policy.same_instance_only && !found.is_same_as(&self.instance) {
            return Err(CliError::cli(
                CliErrorCode::InstanceExited,
                "the instance exited while the command ran, and another instance now serves \
                 the package",
            ));
        }
        Ok(found)
    }

    /// The session of an instance from before the instance route, which
    /// hands it out only through the bootstrap read. That read can wait for
    /// the prepared snapshot, which is why it is not how a current instance
    /// is asked. It is read under the same rule as the request that needs
    /// it, so a session is never fetched from an instance that request may
    /// not go to.
    fn fetch_session(
        &mut self,
        policy: RetryPolicy,
        progress: &mut Progress<'_>,
    ) -> Result<(), CliError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BootstrapSession {
            session_nonce: String,
        }

        progress.note(format_args!(
            "the instance has no instance route; reading its session from the bootstrap read"
        ));
        let session: BootstrapSession = self.get_data(
            LOCAL_BOOTSTRAP_PATH,
            RetryPolicy {
                wait_ready: Duration::ZERO,
                resend_after_transport_failure: true,
                same_instance_only: policy.same_instance_only,
            },
            progress,
        )?;
        let nonce = Nonce::parse(session.session_nonce).ok_or_else(|| {
            CliError::cli(
                CliErrorCode::ResponseMalformed,
                "the instance reported a session that is not a random UUID",
            )
        })?;
        self.instance.set_nonce(nonce);
        Ok(())
    }

    /// Sends a GET and decodes the `data` of its answer.
    pub(crate) fn get_data<T: DeserializeOwned>(
        &mut self,
        path: &str,
        policy: RetryPolicy,
        progress: &mut Progress<'_>,
    ) -> Result<T, CliError> {
        let response = self.send(&Request::get(path), policy, progress)?;
        success_data(path, &response)
    }

    /// Sends `payload` in the request envelope as a POST and decodes the
    /// `data` of its answer.
    pub(crate) fn post_data<P: serde::Serialize, T: DeserializeOwned>(
        &mut self,
        path: &str,
        payload: &P,
        policy: RetryPolicy,
        progress: &mut Progress<'_>,
    ) -> Result<T, CliError> {
        let request = Request::post_json(path, payload).map_err(|error| {
            CliError::cli(
                CliErrorCode::Internal,
                format!("the request to {path} could not be written: {error}"),
            )
        })?;
        let response = self.send(&request, policy, progress)?;
        success_data(path, &response)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::mpsc;

    use super::*;

    fn read(bytes: &[u8]) -> Result<Response, TransportError> {
        read_response(Cursor::new(bytes.to_vec()), MAX_RESPONSE_BODY_BYTES)
    }

    #[test]
    fn a_content_length_body_is_read_exactly() {
        let response = read(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello and more").unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"hello");
    }

    #[test]
    fn header_names_are_matched_without_regard_to_case() {
        let response = read(
            b"HTTP/1.1 200 OK\r\nCONTENT-TYPE: application/json\r\nContent-LENGTH: 2\r\n\r\n{}",
        )
        .unwrap();
        assert_eq!(response.header("content-type"), Some("application/json"));
        assert_eq!(response.header("Content-Type"), Some("application/json"));
        assert_eq!(response.body, b"{}");
    }

    #[test]
    fn a_chunked_body_is_reassembled() {
        let response = read(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4;ext=1\r\nWiki\r\n5\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\nTrailer: x\r\n\r\n",
        )
        .unwrap();
        assert_eq!(response.body, b"Wikipedia in\r\n\r\nchunks.");
    }

    #[test]
    fn a_no_content_answer_has_no_body() {
        let response =
            read(b"HTTP/1.1 204 No Content\r\ncontent-type: text/plain\r\n\r\n").unwrap();
        assert_eq!(response.status, 204);
        assert!(response.body.is_empty());
    }

    #[test]
    fn without_a_length_the_body_runs_to_the_end_of_the_connection() {
        let response = read(b"HTTP/1.1 404 Not Found\r\n\r\nnot found").unwrap();
        assert_eq!(response.status, 404);
        assert_eq!(response.body, b"not found");
    }

    #[test]
    fn an_answer_cut_short_is_refused() {
        for cut in [
            &b""[..],
            b"HTTP/1.1 200 OK\r\ncontent-length: 10",
            b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nshort",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nabc",
        ] {
            assert!(
                matches!(read(cut), Err(TransportError::Truncated)),
                "{:?}",
                String::from_utf8_lossy(cut)
            );
        }
    }

    #[test]
    fn an_answer_that_is_not_http_is_refused() {
        for bad in [
            &b"SSH-2.0-OpenSSH\r\n\r\n"[..],
            b"HTTP/1.1 2000 OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nno colon here\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: ten\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
        ] {
            assert!(
                matches!(read(bad), Err(TransportError::Malformed(_))),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_body_above_the_limit_is_refused_before_it_is_read() {
        let announced = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
            MAX_RESPONSE_BODY_BYTES + 1
        );
        assert!(matches!(
            read(announced.as_bytes()),
            Err(TransportError::TooLarge)
        ));
        let chunk = format!(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n",
            MAX_RESPONSE_BODY_BYTES + 1
        );
        assert!(matches!(
            read(chunk.as_bytes()),
            Err(TransportError::TooLarge)
        ));
        // Read to the end of the connection, the limit still holds.
        let unbounded = b"HTTP/1.1 200 OK\r\n\r\n0123456789";
        assert!(matches!(
            read_response(Cursor::new(unbounded.to_vec()), 9),
            Err(TransportError::TooLarge)
        ));
        assert!(read_response(Cursor::new(unbounded.to_vec()), 10).is_ok());
    }

    /// A one-shot server: hands the raw request to the test and writes
    /// `answer`, then optionally keeps the connection open for `hold`.
    fn serve_once(answer: &'static [u8], hold: Duration) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requests, received) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let count = stream.read(&mut buffer).unwrap_or(0);
                request.extend_from_slice(&buffer[..count]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                if count == 0 {
                    break;
                }
            }
            requests
                .send(String::from_utf8_lossy(&request).to_string())
                .unwrap();
            let _ = stream.write_all(answer);
            let _ = stream.flush();
            thread::sleep(hold);
        });
        (port, received)
    }

    const NONCE: &str = "00000000-0000-4000-8000-0000000000aa";

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn a_get_carries_the_host_and_never_the_session() {
        let (port, requests) = serve_once(
            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
            Duration::ZERO,
        );
        let response = exchange(
            port,
            &Request::get("/api/v1/local/instance"),
            Some(NONCE),
            soon(),
        )
        .expect("an answer");
        assert_eq!(response.body, b"{}");
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with(&format!(
                "GET /api/v1/local/instance HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
            )),
            "{request}"
        );
        assert!(request.contains("Connection: close\r\n"), "{request}");
        assert!(!request.contains(NONCE), "{request}");
        assert!(
            !request.to_ascii_lowercase().contains("x-bcsp-session"),
            "{request}"
        );
        assert!(
            !request.to_ascii_lowercase().contains("origin:"),
            "{request}"
        );
    }

    #[test]
    fn a_post_carries_the_origin_the_session_and_its_length() {
        let (port, requests) = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n", Duration::ZERO);
        let response = exchange(
            port,
            &Request::post_json("/api/v1/query/courses", &serde_json::json!({ "a": 1 })).unwrap(),
            Some(NONCE),
            soon(),
        )
        .expect("an answer");
        assert_eq!(response.status, 204);
        let request = requests.recv().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            head.contains(&format!("Origin: http://127.0.0.1:{port}")),
            "{head}"
        );
        assert!(head.contains(&format!("x-bcsp-session: {NONCE}")), "{head}");
        assert!(head.contains("Content-Type: application/json"), "{head}");
        assert!(
            head.contains(&format!("Content-Length: {}", body.len())),
            "{head}"
        );
        assert_eq!(body, r#"{"protocolVersion":1,"payload":{"a":1}}"#);

        // A PUT is a state change too; an empty POST still says its length.
        let put = Request {
            method: Method::Put,
            path: "/x".to_owned(),
            body: b"{}".to_vec(),
        };
        let encoded = String::from_utf8(put.encode(9, Some(NONCE))).unwrap();
        assert!(encoded.starts_with("PUT /x HTTP/1.1\r\n") && encoded.contains(NONCE));
        let empty = String::from_utf8(
            Request::post("/api/v1/local/exit", Vec::new()).encode(9, Some(NONCE)),
        )
        .unwrap();
        assert!(empty.contains("Content-Length: 0\r\n"), "{empty}");
    }

    #[test]
    fn a_connection_closed_early_is_reported_as_truncated() {
        let (port, _requests) = serve_once(
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nabc",
            Duration::ZERO,
        );
        assert!(matches!(
            exchange(port, &Request::get("/"), None, soon()),
            Err(TransportError::Truncated)
        ));
    }

    #[test]
    fn an_instance_that_stops_answering_runs_into_the_deadline() {
        let (port, _requests) = serve_once(
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nabc",
            Duration::from_secs(3),
        );
        let started = Instant::now();
        let result = exchange(
            port,
            &Request::get("/"),
            None,
            Instant::now() + Duration::from_millis(400),
        );
        assert!(
            matches!(result, Err(TransportError::TimedOut)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn nothing_listening_is_a_connection_failure() {
        let port = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(matches!(
            exchange(port, &Request::get("/"), None, soon()),
            Err(TransportError::Connection(_))
        ));
        assert!(matches!(
            exchange(port, &Request::get("/"), None, Instant::now()),
            Err(TransportError::TimedOut)
        ));
    }

    #[test]
    fn error_answers_are_decoded_from_the_set_their_route_uses() {
        let local = Response {
            status: 503,
            headers: Vec::new(),
            body: br#"{"protocolVersion":1,"error":{"code":"STORAGE_BUSY","messageKey":"local.error.storage_busy","traceId":"00000000-0000-4000-8000-000000000001","details":[]}}"#.to_vec(),
        };
        let error = server_error("/api/v1/local/bootstrap", &local);
        assert_eq!(
            error.code(),
            ErrorCode::Local(LocalApiErrorCode::StorageBusy)
        );
        assert_eq!(unavailable_kind(&error), Unavailable::Busy);

        let malformed = br#"{"protocolVersion":1,"error":{"code":"MALFORMED_REQUEST","messageKey":"error.malformed_request","traceId":"00000000-0000-4000-8000-000000000001","details":[]}}"#.to_vec();
        let on_local = Response {
            status: 400,
            headers: Vec::new(),
            body: malformed.clone(),
        };
        assert_eq!(
            server_error("/api/v1/local/exit", &on_local).code(),
            ErrorCode::Local(LocalApiErrorCode::MalformedRequest)
        );
        // The host's own refusal is from the shared set even on a local path.
        let admission = Response {
            status: 403,
            headers: Vec::new(),
            body: malformed,
        };
        assert_eq!(
            server_error("/api/v1/local/exit", &admission).code(),
            ErrorCode::Shared(ApiErrorCode::MalformedRequest)
        );

        let not_ready = Response {
            status: 503,
            headers: Vec::new(),
            body: br#"{"protocolVersion":1,"error":{"code":"SEARCH_DATA_NOT_READY","messageKey":"error.search_data_not_ready","traceId":"00000000-0000-4000-8000-000000000001","details":[{"kind":"TARGET_NOT_READY","target":{"term":"92026","campus":"NB"}}]}}"#.to_vec(),
        };
        let error = server_error("/api/v1/query/courses", &not_ready);
        assert_eq!(unavailable_kind(&error), Unavailable::NotReady);
        assert_eq!(error.details()[0]["kind"], "TARGET_NOT_READY");

        // Not an error envelope at all: an older instance's plain 404.
        let plain = Response {
            status: 404,
            headers: Vec::new(),
            body: b"not found".to_vec(),
        };
        let error = server_error("/api/v1/local/instance", &plain);
        assert_eq!(error.code_name(), "RESPONSE_MALFORMED");
        assert_eq!(error.http_status(), Some(404));
    }
}

/// The repeat rules of [`InstanceClient`] against a scripted instance.
#[cfg(test)]
mod client_tests {
    use std::collections::{HashMap, VecDeque};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cli::CliPackage;
    use crate::cli::discover::Discovery;
    use crate::cli::output::ExitStatus;
    use crate::{LOCAL_INSTANCE_LOCK_FILE_NAME, LOCAL_INSTANCE_PATH};

    const NONCE: &str = "00000000-0000-4000-8000-0000000000aa";
    const LEGACY_NONCE: &str = "00000000-0000-4000-8000-0000000000bb";
    const TEST_PATH: &str = "/api/v1/query/test";

    /// An answer with the headers the RBCSP host puts on every answer.
    fn answer(status: u16, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\ncache-control: no-store\r\nx-content-type-options: nosniff\r\nx-frame-options: DENY\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn instance_answer() -> Vec<u8> {
        instance_answer_as(4242, NONCE)
    }

    /// The instance route of the process `pid` with session `nonce`.
    fn instance_answer_as(pid: u32, nonce: &str) -> Vec<u8> {
        answer(
            200,
            &format!(
                r#"{{"protocolVersion":1,"data":{{"contractVersion":1,"mode":"HEADLESS","lifecycle":"RUNNING","release":"{}","pid":{pid},"startedAt":"2026-11-20T00:00:00Z","sessionNonce":"{nonce}","pages":0,"watchConnections":0,"idleExit":null}}}}"#,
                env!("CARGO_PKG_VERSION")
            ),
        )
    }

    fn error_answer(status: u16, code: &str, message_key: &str) -> Vec<u8> {
        answer(
            status,
            &format!(
                r#"{{"protocolVersion":1,"error":{{"code":"{code}","messageKey":"{message_key}","traceId":"00000000-0000-4000-8000-000000000001","details":[]}}}}"#
            ),
        )
    }

    fn data_answer() -> Vec<u8> {
        answer(200, r#"{"protocolVersion":1,"data":{"value":7}}"#)
    }

    #[derive(serde::Deserialize)]
    struct TestData {
        value: u32,
    }

    /// A fake instance answering each path from its own queue, in order,
    /// and recording every request's head.
    struct FakeInstance {
        port: u16,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl FakeInstance {
        fn serve(script: Vec<(&'static str, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut queues: HashMap<&'static str, VecDeque<Vec<u8>>> = HashMap::new();
            for (path, response) in script {
                queues.entry(path).or_default().push_back(response);
            }
            let recorded = seen.clone();
            thread::spawn(move || {
                while queues.values().any(|queue| !queue.is_empty()) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let head = read_request(&mut stream);
                    let path = head
                        .split(' ')
                        .nth(1)
                        .unwrap_or_default()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    recorded.lock().unwrap().push(head);
                    let response = queues
                        .get_mut(path.as_str())
                        .and_then(VecDeque::pop_front)
                        .unwrap_or_else(|| answer(500, "{}"));
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                }
            });
            Self { port, seen }
        }

        fn requests_to(&self, path: &str) -> Vec<String> {
            let prefix = format!(" {path} HTTP/1.1");
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|head| {
                    head.lines()
                        .next()
                        .is_some_and(|line| line.contains(&prefix))
                })
                .cloned()
                .collect()
        }
    }

    /// The head of one request, after reading its body so closing the
    /// connection does not reset it.
    fn read_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut byte = [0_u8; 1];
        while !bytes.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => bytes.push(byte[0]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&bytes).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        let mut body = vec![0_u8; length];
        let _ = stream.read_exact(&mut body);
        head
    }

    /// A package whose record names the fake instance.
    fn package_at(port: u16) -> (tempfile::TempDir, CliPackage) {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("RBCSP.exe");
        std::fs::write(&executable, b"test executable").unwrap();
        let data = temp.path().join(crate::LOCAL_DATA_DIRECTORY_NAME);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join(LOCAL_INSTANCE_LOCK_FILE_NAME),
            format!("http://127.0.0.1:{port}/\n"),
        )
        .unwrap();
        (temp, CliPackage::from_executable(executable))
    }

    fn found(reach: &Reach<'_>) -> LiveInstance {
        match reach.discover().unwrap() {
            Discovery::Live(instance) => instance,
            Discovery::NotRunning(state) => panic!("not found: {state:?}"),
        }
    }

    fn policy(wait_ready: Duration) -> RetryPolicy {
        RetryPolicy {
            wait_ready,
            resend_after_transport_failure: true,
            same_instance_only: false,
        }
    }

    fn progress(sink: &mut Vec<u8>) -> Progress<'_> {
        Progress {
            stderr: sink,
            verbose: true,
        }
    }

    #[test]
    fn a_busy_answer_is_asked_again_after_a_second() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (
                TEST_PATH,
                error_answer(503, "STORAGE_BUSY", "local.error.storage_busy"),
            ),
            (TEST_PATH, data_answer()),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let started = Instant::now();
        let data: TestData = client
            .get_data(TEST_PATH, policy(Duration::ZERO), &mut progress(&mut notes))
            .unwrap();
        assert_eq!(data.value, 7);
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(fake.requests_to(TEST_PATH).len(), 2);
        assert!(String::from_utf8(notes).unwrap().contains("STORAGE_BUSY"));
    }

    #[test]
    fn a_busy_answer_past_the_deadline_is_returned_with_when_to_retry() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (
                TEST_PATH,
                error_answer(503, "UPSTREAM_UNAVAILABLE", "error.upstream_unavailable"),
            ),
            (
                TEST_PATH,
                error_answer(503, "UPSTREAM_UNAVAILABLE", "error.upstream_unavailable"),
            ),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach = Reach::new(
            &package,
            Instant::now() + Duration::from_millis(2_500),
            None,
        )
        .unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        // After 1 s the second answer is busy too, and the next wait, 2 s,
        // would end past the deadline.
        let error = client
            .send(
                &Request::get(TEST_PATH),
                policy(Duration::ZERO),
                &mut progress(&mut notes),
            )
            .expect_err("still busy");
        assert_eq!(error.code_name(), "UPSTREAM_UNAVAILABLE");
        assert_eq!(error.exit(), ExitStatus::Unavailable);
        assert!(error.retryable());
        assert_eq!(fake.requests_to(TEST_PATH).len(), 2);
    }

    #[test]
    fn data_not_ready_is_awaited_for_the_wait_ready_period_only() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (
                TEST_PATH,
                error_answer(503, "SEARCH_DATA_NOT_READY", "error.search_data_not_ready"),
            ),
            (TEST_PATH, data_answer()),
            (
                TEST_PATH,
                error_answer(503, "CATALOG_NOT_READY", "error.catalog_not_ready"),
            ),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let started = Instant::now();
        let data: TestData = client
            .get_data(
                TEST_PATH,
                policy(Duration::from_secs(5)),
                &mut progress(&mut notes),
            )
            .unwrap();
        assert_eq!(data.value, 7);
        assert!(
            started.elapsed() >= Duration::from_millis(1_900),
            "{:?}",
            started.elapsed()
        );

        // With less time to wait than one interval, the answer is returned
        // at once, saying when to ask again.
        let started = Instant::now();
        let error = client
            .send(
                &Request::get(TEST_PATH),
                policy(Duration::from_secs(1)),
                &mut progress(&mut notes),
            )
            .expect_err("not ready");
        assert_eq!(error.code_name(), "CATALOG_NOT_READY");
        assert_eq!(error.exit(), ExitStatus::Unavailable);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(fake.requests_to(TEST_PATH).len(), 3);
    }

    #[test]
    fn a_misdirected_answer_finds_the_instance_again_and_asks_once_more() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (
                TEST_PATH,
                error_answer(421, "MALFORMED_REQUEST", "error.malformed_request"),
            ),
            (TEST_PATH, data_answer()),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let data: TestData = client
            .get_data(TEST_PATH, policy(Duration::ZERO), &mut progress(&mut notes))
            .unwrap();
        assert_eq!(data.value, 7);
        assert_eq!(
            fake.requests_to(LOCAL_INSTANCE_PATH).len(),
            2,
            "found again once"
        );
        assert_eq!(fake.requests_to(TEST_PATH).len(), 2);
    }

    #[test]
    fn a_refusal_that_stays_after_finding_the_instance_again_is_instance_unavailable() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (
                TEST_PATH,
                error_answer(403, "MALFORMED_REQUEST", "error.malformed_request"),
            ),
            (
                TEST_PATH,
                error_answer(403, "MALFORMED_REQUEST", "error.malformed_request"),
            ),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let error = client
            .send(
                &Request::post(TEST_PATH, b"{}".to_vec()),
                policy(Duration::ZERO),
                &mut progress(&mut notes),
            )
            .expect_err("refused twice");
        assert_eq!(
            error.code(),
            ErrorCode::Shared(ApiErrorCode::MalformedRequest)
        );
        assert_eq!(error.exit(), ExitStatus::InstanceUnavailable);
        assert!(error.retryable());
        // The session went with both state-changing requests, and nowhere
        // into the notes.
        for request in fake.requests_to(TEST_PATH) {
            assert!(
                request.contains(&format!("x-bcsp-session: {NONCE}")),
                "{request}"
            );
        }
        assert!(!String::from_utf8(notes).unwrap().contains(NONCE));
    }

    /// After a refusal the package is served by another process, with
    /// another session, which answers the repeat with `then` when there is
    /// one.
    fn taken_over(then: Option<Vec<u8>>) -> FakeInstance {
        let mut script = vec![
            (LOCAL_INSTANCE_PATH, instance_answer()),
            (LOCAL_INSTANCE_PATH, instance_answer_as(4343, LEGACY_NONCE)),
            (
                TEST_PATH,
                error_answer(403, "MALFORMED_REQUEST", "error.malformed_request"),
            ),
        ];
        script.extend(then.map(|answer| (TEST_PATH, answer)));
        FakeInstance::serve(script)
    }

    #[test]
    fn a_request_bound_to_its_instance_is_not_repeated_to_another() {
        let fake = taken_over(None);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let error = client
            .send(
                &Request::post(TEST_PATH, b"{}".to_vec()),
                RetryPolicy {
                    same_instance_only: true,
                    ..policy(Duration::ZERO)
                },
                &mut progress(&mut notes),
            )
            .expect_err("the instance it was for has gone");
        assert_eq!(error.code_name(), "INSTANCE_EXITED");
        assert_eq!(error.exit(), ExitStatus::InstanceUnavailable);
        let sent = fake.requests_to(TEST_PATH);
        assert_eq!(sent.len(), 1, "nothing went to the other instance");
        assert!(sent[0].contains(&format!("x-bcsp-session: {NONCE}")));
        assert_eq!(fake.requests_to(LOCAL_INSTANCE_PATH).len(), 2);
    }

    #[test]
    fn an_unbound_request_goes_to_whichever_instance_serves_the_package_now() {
        let fake = taken_over(Some(data_answer()));
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let response = client
            .send(
                &Request::post(TEST_PATH, b"{}".to_vec()),
                policy(Duration::ZERO),
                &mut progress(&mut notes),
            )
            .expect("the other instance answers");
        assert_eq!(response.status, 200);
        let sent = fake.requests_to(TEST_PATH);
        assert_eq!(sent.len(), 2);
        // Sent again with the session of the instance found the second time.
        assert!(sent[1].contains(&format!("x-bcsp-session: {LEGACY_NONCE}")));
        assert_eq!(
            client.into_instance().facts().map(|facts| facts.pid),
            Some(4343)
        );
    }

    #[test]
    fn an_instance_from_before_the_instance_route_hands_its_session_out_through_bootstrap() {
        let fake = FakeInstance::serve(vec![
            (LOCAL_INSTANCE_PATH, answer(404, "not found")),
            ("/", answer(200, "<!doctype html>")),
            (
                LOCAL_BOOTSTRAP_PATH,
                answer(
                    200,
                    &format!(
                        r#"{{"protocolVersion":1,"data":{{"sessionNonce":"{LEGACY_NONCE}","settings":{{}}}}}}"#
                    ),
                ),
            ),
            ("/api/v1/local/exit", answer(204, "")),
        ]);
        let (_temp, package) = package_at(fake.port);
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(30), None).unwrap();
        let instance = found(&reach);
        assert!(
            instance.facts().is_none(),
            "an older instance reports nothing"
        );
        assert!(instance.nonce().is_none());
        let mut client = InstanceClient::new(&mut reach, instance);
        let mut notes = Vec::new();
        let response = client
            .send(
                &Request::post("/api/v1/local/exit", Vec::new()),
                policy(Duration::ZERO),
                &mut progress(&mut notes),
            )
            .unwrap();
        assert_eq!(response.status, 204);
        let bootstrap = fake.requests_to(LOCAL_BOOTSTRAP_PATH);
        assert_eq!(bootstrap.len(), 1);
        assert!(!bootstrap[0].to_ascii_lowercase().contains("x-bcsp-session"));
        let exit = fake.requests_to("/api/v1/local/exit");
        assert_eq!(exit.len(), 1);
        assert!(
            exit[0].contains(&format!("x-bcsp-session: {LEGACY_NONCE}")),
            "{}",
            exit[0]
        );
        assert!(exit[0].contains(&format!("Origin: http://127.0.0.1:{}", fake.port)));
    }
}
