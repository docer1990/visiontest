mod transfer;
use crate::read_operations::Platform;
use crate::trace::{Metric, Span, Stage};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes};
use hyper::client::conn::http1;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use std::cell::Cell;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::runtime::{Builder, Runtime};

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const CANCELLATION_INTERVAL: Duration = Duration::from_millis(25);

struct Response {
    status: StatusCode,
    body: Vec<u8>,
}

#[derive(Default)]
struct ExchangeState {
    dispatched: Cell<bool>,
    sent: Cell<Option<u64>>,
    received: Cell<Option<u64>>,
    timing: Cell<Option<header::HeaderValue>>,
}

pub struct HostHttp {
    address: SocketAddr,
    runtime: Runtime,
    trace: Option<Span>,
}

#[derive(Debug)]
pub enum HttpError {
    Transport {
        source: anyhow::Error,
        possibly_dispatched: bool,
    },
    Status {
        code: u16,
        body: Vec<u8>,
    },
    Deadline {
        possibly_dispatched: bool,
    },
    Cancelled {
        possibly_dispatched: bool,
    },
    BodyTooLarge,
}

impl HttpError {
    pub fn possibly_dispatched(&self) -> bool {
        match self {
            Self::Transport {
                possibly_dispatched,
                ..
            }
            | Self::Deadline {
                possibly_dispatched,
            }
            | Self::Cancelled {
                possibly_dispatched,
            } => *possibly_dispatched,
            Self::Status { .. } | Self::BodyTooLarge => true,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport { source, .. } => {
                write!(formatter, "Automation HTTP transport failed: {source}")
            }
            Self::Status { code, body } => {
                // Bound bytes before lossy decoding, then cap the expanded UTF-8 detail.
                const LIMIT: usize = 4096;
                let detail = String::from_utf8_lossy(&body[..body.len().min(LIMIT)]);
                let end = detail.floor_char_boundary(LIMIT);
                write!(formatter, "HTTP error: {code} - {}", &detail[..end])?;
                if body.len() > LIMIT || end < detail.len() {
                    formatter.write_str("…")?;
                }
                Ok(())
            }
            Self::Deadline { .. } => formatter.write_str("Automation HTTP deadline exceeded"),
            Self::Cancelled { .. } => formatter.write_str("Automation HTTP request cancelled"),
            Self::BodyTooLarge => formatter.write_str("Automation HTTP response exceeds 64 MiB"),
        }
    }
}

impl std::error::Error for HttpError {}

impl HostHttp {
    pub fn traced(platform: Platform, trace: Option<&Span>) -> std::io::Result<Self> {
        crate::trace::trace_result(trace, Stage::ComponentInit, |_| {
            Self::for_platform(platform)
        })
        .map(|http| http.with_trace(trace))
    }

    pub fn for_platform(platform: Platform) -> std::io::Result<Self> {
        let port = match platform {
            Platform::Android => 9008,
            Platform::Ios => 9009,
        };
        Self::new(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    }

    pub fn new(address: SocketAddr) -> std::io::Result<Self> {
        if !address.ip().is_loopback() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Automation HTTP requires a loopback address",
            ));
        }
        let runtime = Builder::new_current_thread().enable_all().build()?;
        Ok(Self {
            address,
            runtime,
            trace: None,
        })
    }

    pub fn with_trace(mut self, trace: Option<&Span>) -> Self {
        self.trace = trace.cloned();
        self
    }

    pub fn trace(&self) -> Option<&Span> {
        self.trace.as_ref()
    }

    pub fn health(&self, deadline: Instant, cancelled: &AtomicBool) -> Result<bool, HttpError> {
        self.exchange(None, deadline, cancelled, || true, self.trace())
            .map(|(status, _)| status == StatusCode::OK)
    }

    pub fn post_json(
        &self,
        body: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, HttpError> {
        self.post_json_if(body, deadline, cancelled, || true)
    }

    pub fn post_json_if(
        &self,
        body: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
        can_send: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, HttpError> {
        self.post_json_traced(body, deadline, cancelled, can_send, self.trace())
    }

    pub(crate) fn post_json_traced(
        &self,
        body: &[u8],
        deadline: Instant,
        cancelled: &AtomicBool,
        can_send: impl FnOnce() -> bool,
        trace: Option<&Span>,
    ) -> Result<Vec<u8>, HttpError> {
        let (status, body) = self.exchange(Some(body), deadline, cancelled, can_send, trace)?;
        if status != StatusCode::OK {
            return Err(HttpError::Status {
                code: status.as_u16(),
                body,
            });
        }
        Ok(body)
    }

    fn exchange(
        &self,
        body: Option<&[u8]>,
        deadline: Instant,
        cancelled: &AtomicBool,
        can_send: impl FnOnce() -> bool,
        trace: Option<&Span>,
    ) -> Result<(StatusCode, Vec<u8>), HttpError> {
        let span = trace.map(|trace| {
            trace.child(if body.is_some() {
                Stage::HttpExchange
            } else {
                Stage::Health
            })
        });
        let state = ExchangeState::default();
        let result = check_start(deadline, cancelled).and_then(|()| {
            self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = wait_for_cancellation(cancelled) => Err(HttpError::Cancelled {
                        possibly_dispatched: state.dispatched.get(),
                    }),
                    () = tokio::time::sleep_until(deadline.into()) => Err(HttpError::Deadline {
                        possibly_dispatched: state.dispatched.get(),
                    }),
                    result = self.request(body, &state, deadline, cancelled, can_send, span.as_ref()) => result,
                }
            })
        });
        if let Some(span) = span {
            if body.is_some() {
                if let Some(sent) = state.sent.get() {
                    span.metric(Metric::RequestBytes, sent);
                }
                if let Some(received) = state.received.get() {
                    span.metric(Metric::ResponseBytes, received);
                }
                span.native_response(
                    state
                        .timing
                        .take()
                        .as_ref()
                        .map(header::HeaderValue::as_bytes),
                );
            }
            match &result {
                Ok(response) if body.is_none() => {
                    span.operation_outcome(response.status == StatusCode::OK);
                    span.finish(0);
                }
                Ok(response) if response.status == StatusCode::OK => span.finish(0),
                Err(HttpError::Cancelled { .. }) => span.cancelled(),
                Err(HttpError::Deadline { .. }) => span.timeout(),
                _ => span.transport_error(),
            }
        }
        result.map(|response| (response.status, response.body))
    }

    async fn request(
        &self,
        body: Option<&[u8]>,
        state: &ExchangeState,
        deadline: Instant,
        cancelled: &AtomicBool,
        can_send: impl FnOnce() -> bool,
        trace: Option<&Span>,
    ) -> Result<Response, HttpError> {
        let transport = |source| HttpError::Transport {
            source,
            possibly_dispatched: state.dispatched.get(),
        };
        let socket = TcpStream::connect(self.address)
            .await
            .map_err(|error| transport(error.into()))?;
        let socket = transfer::Transport::new(socket, trace.and(body).map(|_| &state.sent));
        let (mut client, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|error| transport(error.into()))?;
        let mut builder = Request::builder().header(header::HOST, self.address.to_string());
        let request_body = match body {
            Some(data) => {
                if let Some(trace) = trace {
                    builder = builder.header("X-VisionTest-Trace", trace.request_header());
                }
                builder = builder
                    .method(Method::POST)
                    .uri("/jsonrpc")
                    .header(header::CONTENT_TYPE, "application/json");
                Bytes::copy_from_slice(data)
            }
            None => {
                builder = builder.method(Method::GET).uri("/health");
                Bytes::new()
            }
        };
        let request = builder
            .body(Full::new(request_body))
            .map_err(|error| transport(error.into()))?;

        let response = async {
            check_start(deadline, cancelled)?;
            // The caller can disconnect during health checks or TCP setup.
            if !can_send() {
                return Err(HttpError::Cancelled {
                    possibly_dispatched: false,
                });
            }
            state.dispatched.set(true);
            let mut response = client
                .send_request(request)
                .await
                .map_err(|error| transport(error.into()))?;
            let status = response.status();
            let mut buffer = Vec::new();
            if body.is_some() {
                if trace.is_some() {
                    state.received.set(Some(0));
                    state
                        .timing
                        .set(response.headers_mut().remove("X-VisionTest-Timing"));
                }
                let body = response.body_mut();
                if body.size_hint().lower() > MAX_BODY_BYTES as u64 {
                    return Err(HttpError::BodyTooLarge);
                }
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|error| transport(error.into()))?;
                    if let Some(data) = frame.data_ref() {
                        if trace.is_some() {
                            state
                                .received
                                .set(Some(buffer.len() as u64 + data.len() as u64));
                        }
                        if data.len() > MAX_BODY_BYTES - buffer.len() {
                            return Err(HttpError::BodyTooLarge);
                        }
                        buffer.extend_from_slice(data);
                    }
                }
            }
            Ok(Response {
                status,
                body: buffer,
            })
        };
        // Poll the connection inside the request so dropping the request closes the socket.
        tokio::pin!(response);
        tokio::select! {
            biased;
            result = &mut response => result,
            result = connection => {
                result.map_err(|error| transport(error.into()))?;
                response.await
            },
        }
    }
}

fn check_start(deadline: Instant, cancelled: &AtomicBool) -> Result<(), HttpError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(HttpError::Cancelled {
            possibly_dispatched: false,
        });
    }
    if Instant::now() >= deadline {
        return Err(HttpError::Deadline {
            possibly_dispatched: false,
        });
    }
    Ok(())
}

async fn wait_for_cancellation(cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::Acquire) {
        tokio::time::sleep(CANCELLATION_INTERVAL).await;
    }
}
