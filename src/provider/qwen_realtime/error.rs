//! Typed private errors; only the existing payload-free Fault crosses the port.

use std::panic::Location;

use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Error as WsError;

use crate::component::execution::{
    ReactionPortFault as Fault, ReactionPortFaultCode as Code, ReactionPortFaultReason as Reason,
};

#[derive(Debug, thiserror::Error)]
#[error("{check} at {file}:{line}")]
pub(crate) struct ProtocolCheck {
    pub(super) check: &'static str,
    pub(super) file: &'static str,
    pub(super) line: u32,
    pub(super) details: Value,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("HTTP {operation} failed: {source}")]
    Http {
        operation: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("WebSocket upgrade rejected with HTTP {status}")]
    HandshakeStatus { status: reqwest::StatusCode },
    #[error("invalid WebSocket upgrade: {check}")]
    Handshake { check: &'static str, details: Value },
    #[error("WebSocket {operation} failed: {source}")]
    WebSocket {
        operation: &'static str,
        #[source]
        source: WsError,
    },
    #[error("invalid provider JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid provider output: {0}")]
    OutputJson(#[source] serde_json::Error),
    #[error("local limit {name} exceeded ({observed} > {limit})")]
    Limit {
        name: &'static str,
        limit: usize,
        observed: usize,
        fault: Fault,
    },
    #[error("local protocol check failed: {source}")]
    Protocol {
        #[source]
        source: ProtocolCheck,
        terminal: bool,
    },
    #[error("{operation} exceeded local timeout of {millis}ms")]
    Timeout {
        operation: &'static str,
        millis: u64,
    },
    #[error("peer closed the WebSocket ({code:?})")]
    PeerClose {
        code: Option<u16>,
        reason: Option<String>,
    },
    #[error("WebSocket stream ended without a Close frame")]
    StreamEnd,
    #[error("provider returned an error event")]
    PeerError { fault: Fault, event: Value },
    #[error(transparent)]
    Port(#[from] Fault),
    #[error("session owner ended its internal event channel")]
    InternalChannelClosed,
    #[error("session owner requested local shutdown")]
    LocalShutdown,
}

impl Error {
    #[track_caller]
    pub(super) fn protocol(check: &'static str, terminal: bool, details: Value) -> Self {
        let site = Location::caller();
        Self::Protocol {
            source: ProtocolCheck {
                check,
                file: site.file(),
                line: site.line(),
                details,
            },
            terminal,
        }
    }

    pub(super) fn fault(&self) -> Fault {
        Fault::from(self)
    }

    pub(super) fn fields(&self) -> Value {
        let (cause, origin, operation) = match self {
            Self::Http { operation, .. } => ("handshake_transport", "transport", *operation),
            Self::HandshakeStatus { .. } => ("handshake_rejected", "peer", "connect"),
            Self::Handshake { .. } => ("handshake_protocol", "local", "connect"),
            Self::WebSocket { operation, .. } => (
                if operation.starts_with("write") {
                    "write_error"
                } else {
                    "read_error"
                },
                "transport",
                *operation,
            ),
            Self::Json(_) | Self::OutputJson(_) => ("json_decode", "local", "decode_json"),
            Self::Limit { .. } => ("local_limit", "local", "admit_event"),
            Self::Protocol { .. } => ("local_protocol", "local", "admit_event"),
            Self::Timeout { operation, .. } => ("timeout", "local", *operation),
            Self::PeerClose { .. } => ("peer_close", "peer", "read"),
            Self::StreamEnd => ("stream_eof", "transport", "read"),
            Self::PeerError { .. } => ("peer_error", "peer", "admit_event"),
            Self::Port(_) => ("port_failure", "local", "session"),
            Self::InternalChannelClosed => {
                ("internal_channel_closed", "local", "session_owner_dropped")
            }
            Self::LocalShutdown => ("local_shutdown", "local", "close"),
        };
        let fault = self.fault();
        let mut fields = json!({"cause":cause,"origin":origin,"operation":operation,
            "fault_code":format!("{:?}",fault.code()), "fault_reason":format!("{:?}",fault.reason()),
            "fault_kind":format!("{:?}",fault.kind())});
        match self {
            Self::Http { source, .. } => {
                // reqwest owns the original source chain. Keep it internally,
                // but project classifications only: nested errors may contain
                // URLs or request data even after without_url().
                fields["error_kind"] = json!(if source.is_connect() {
                    "http_connect"
                } else if source.is_timeout() {
                    "http_timeout"
                } else {
                    "http_transport"
                });
                fields["http_status"] = json!(source.status().map(|s| s.as_u16()));
                fields["error_chain"] = source_chain(source);
            }
            Self::HandshakeStatus { status } => {
                fields["http_status"] = json!(status.as_u16());
            }
            Self::Handshake { check, details } => {
                fields["check"] = json!(check);
                fields["details"] = details.clone();
            }
            Self::WebSocket { source, .. } => {
                let kind = match source {
                    WsError::Io(_) => "io",
                    WsError::Tls(_) => "tls",
                    WsError::Capacity(_) => "capacity",
                    WsError::Protocol(_) => "websocket_protocol",
                    WsError::Utf8(_) => "utf8",
                    WsError::ConnectionClosed => "connection_closed",
                    WsError::AlreadyClosed => "already_closed",
                    WsError::Http(_) => "http",
                    WsError::HttpFormat(_) => "http_format",
                    _ => "websocket",
                };
                fields["error_kind"] = json!(kind);
                fields["error_chain"] = source_chain(source);
                if let WsError::Protocol(error) = source {
                    fields["protocol_error"] = json!(safe_protocol(error));
                }
                if let WsError::Capacity(error) = source {
                    fields["capacity_error"] = json!(format!("{error:?}"));
                }
                if let WsError::Io(error) = source {
                    fields["io_kind"] = json!(format!("{:?}", error.kind()));
                    fields["os_code"] = json!(error.raw_os_error());
                }
            }
            Self::Json(error) | Self::OutputJson(error) => {
                fields["error_kind"] = json!(format!("{:?}", error.classify()));
                fields["json_line"] = json!(error.line());
                fields["json_column"] = json!(error.column());
                fields["error_chain"] = json!(["serde_json", fields["error_kind"]]);
            }
            Self::Protocol { source, .. } => {
                fields["check"] = json!(source.check);
                fields["source_file"] = json!(source.file);
                fields["source_line"] = json!(source.line);
                fields["details"] = source.details.clone();
            }
            Self::Limit {
                name,
                limit,
                observed,
                ..
            } => {
                fields["check"] = json!(name);
                fields["details"] = json!({"limit":limit,"observed":observed});
            }
            Self::Timeout { millis, .. } => {
                fields["timeout_ms"] = json!(millis);
            }
            Self::PeerClose { code, reason } => {
                fields["details"] = json!({"close_code":code,"close_reason":super::diagnostics::bounded(reason.as_deref(),123)});
            }
            Self::PeerError { event, .. } => {
                // Error prose is not required for classification, and may echo
                // provider/user text. IDs are correlated separately by owner.
                let peer = if event["error"].is_object() {
                    &event["error"]
                } else {
                    &event["response"]["status_details"]["error"]
                };
                fields["peer_error_code"] = code_value(&peer["code"]);
                fields["peer_error_type"] = code_value(&peer["type"]);
            }
            _ => {}
        }
        fields
    }
}

impl From<&Error> for Fault {
    fn from(error: &Error) -> Self {
        match error {
            Error::Http { .. } => Fault::retryable(Code::Unavailable, Reason::Transport),
            Error::HandshakeStatus { status } => match *status {
                reqwest::StatusCode::UNAUTHORIZED => {
                    Fault::terminal(Code::Rejected, Reason::Authentication)
                }
                reqwest::StatusCode::FORBIDDEN => {
                    Fault::terminal(Code::Rejected, Reason::Authorization)
                }
                reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    Fault::retryable(Code::Unavailable, Reason::RateLimited)
                }
                status if status.is_server_error() => {
                    Fault::retryable(Code::Unavailable, Reason::Transport)
                }
                _ => Fault::retryable(Code::Rejected, Reason::UpstreamRejected),
            },
            Error::Handshake { .. } | Error::Json(_) => {
                Fault::retryable(Code::Protocol, Reason::ResponseProtocol)
            }
            Error::OutputJson(_) => Fault::terminal(Code::Protocol, Reason::ResponseProtocol),
            Error::Limit { fault, .. } => *fault,
            Error::Protocol { terminal, .. } => {
                if *terminal {
                    Fault::terminal(Code::Protocol, Reason::ResponseProtocol)
                } else {
                    Fault::retryable(Code::Protocol, Reason::ResponseProtocol)
                }
            }
            Error::WebSocket { source, .. } => match source {
                WsError::Capacity(_) => Fault::retryable(Code::Limit, Reason::OutputLimit),
                WsError::Protocol(_) | WsError::Utf8(_) => {
                    Fault::retryable(Code::Protocol, Reason::ResponseProtocol)
                }
                _ => Fault::retryable(Code::Unavailable, Reason::StreamTransport),
            },
            Error::Timeout {
                operation: "connect",
                ..
            } => Fault::retryable(Code::Unavailable, Reason::Transport),
            Error::Timeout { .. } => Fault::retryable(Code::Unavailable, Reason::StreamTimeout),
            Error::PeerClose { .. }
            | Error::StreamEnd
            | Error::InternalChannelClosed
            | Error::LocalShutdown => Fault::retryable(Code::Unavailable, Reason::StreamTransport),
            Error::PeerError { fault, .. } | Error::Port(fault) => *fault,
        }
    }
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        Self::from(&error)
    }
}

fn source_chain(error: &(dyn std::error::Error + 'static)) -> Value {
    let mut chain = Vec::new();
    let mut current = Some(error);
    while let Some(source) = current {
        if chain.len() == 8 {
            break;
        }
        let fact = if let Some(error) = source.downcast_ref::<std::io::Error>() {
            json!({"type":"io","kind":format!("{:?}",error.kind()),"os_code":error.raw_os_error()})
        } else if let Some(error) = source.downcast_ref::<reqwest::Error>() {
            json!({"type":"reqwest","is_connect":error.is_connect(),"is_timeout":error.is_timeout(),"is_body":error.is_body(),"is_decode":error.is_decode()})
        } else if let Some(error) = source.downcast_ref::<WsError>() {
            json!({"type":"tungstenite","protocol_error":match error {WsError::Protocol(p)=>Some(safe_protocol(p)),_=>None}})
        } else {
            // Unknown concrete source types are retained in Error itself. Never
            // project their Display/Debug, which can include URLs or headers.
            json!({"type":"opaque_source","message_retained_privately":true})
        };
        chain.push(fact);
        current = source.source();
    }
    json!(chain)
}
fn safe_protocol(error: &tokio_tungstenite::tungstenite::error::ProtocolError) -> String {
    // Most variants contain only fixed protocol facts; these variants contain
    // peer-authored header values and therefore expose only their variant name.
    use tokio_tungstenite::tungstenite::error::ProtocolError as P;
    match error {
        P::InvalidHeader(_) => "InvalidHeader".to_owned(),
        _ => format!("{error:?}").chars().take(256).collect(),
    }
}

fn code_value(value: &Value) -> Value {
    match value {
        Value::Number(_) => value.clone(),
        Value::String(code)
            if code.len() <= 128
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
        {
            json!(code)
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests;
