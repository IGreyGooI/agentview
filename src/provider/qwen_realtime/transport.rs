use std::time::Duration;

use futures::{Sink, SinkExt, Stream, StreamExt};
use reqwest::{header, Client, StatusCode, Upgraded};
use serde_json::Value;
use tokio::time::timeout;
use tokio_tungstenite::{
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
        Error as WsError, Message,
    },
    WebSocketStream,
};
use url::Url;

use crate::component::execution::ReactionPortFault as Fault;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;

pub(crate) type Socket = WebSocketStream<Upgraded>;

#[cfg(test)]
pub(super) async fn connect(
    client: &Client,
    endpoint: &Url,
    authorization: header::HeaderValue,
) -> Result<Socket, Fault> {
    observed::connect(client, endpoint, authorization)
        .await
        .map_err(Into::into)
}
pub(crate) async fn connect_with_header(
    client: &Client,
    endpoint: &Url,
    name: header::HeaderName,
    credential: header::HeaderValue,
) -> Result<Socket, Fault> {
    observed::connect_with_header(client, endpoint, name, credential)
        .await
        .map_err(Into::into)
}
pub(crate) async fn send(
    socket: &mut (impl Sink<Message, Error = WsError> + Unpin),
    raw: String,
) -> Result<(), Fault> {
    observed::send(socket, raw).await.map_err(Into::into)
}
#[cfg(test)]
pub(super) async fn receive(
    socket: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
) -> Result<(Value, usize), Fault> {
    observed::receive(socket).await.map_err(Into::into)
}
pub(crate) async fn receive_unbounded(
    socket: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
) -> Result<(Value, usize), Fault> {
    observed::receive_unbounded(socket)
        .await
        .map_err(Into::into)
}
#[track_caller]
pub(crate) fn protocol_fault() -> Fault {
    observed::protocol_fault().into()
}

pub(crate) mod observed {
    use super::super::error::Error;
    use super::*;
    pub(crate) async fn connect(
        client: &Client,
        endpoint: &Url,
        authorization: header::HeaderValue,
    ) -> Result<Socket, Error> {
        connect_with_header(client, endpoint, header::AUTHORIZATION, authorization).await
    }

    pub(crate) async fn connect_with_header(
        client: &Client,
        endpoint: &Url,
        credential_header: header::HeaderName,
        credential: header::HeaderValue,
    ) -> Result<Socket, Error> {
        timeout(CONNECT_TIMEOUT, async {
        // Use the HTTP client for the upgrade so TLS/proxies and sensitive header
        // handling are shared with the other HTTP-backed providers.
        let key = generate_key();
        let response = client
            .get(endpoint.clone())
            .header(credential_header, credential)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, key.as_str())
            .send()
            .await
            .map_err(|source| Error::Http {operation:"connect", source:source.without_url()})?;

        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::HandshakeStatus { status:response.status() });
        }

        let headers = response.headers();
        let expected_accept = derive_accept_key(key.as_bytes());
        if !header_has_token(headers, header::CONNECTION, "upgrade")
            || !header_has_token(headers, header::UPGRADE, "websocket")
            || headers
                .get(header::SEC_WEBSOCKET_ACCEPT)
                .and_then(|value| value.to_str().ok())
                != Some(expected_accept.as_str())
            || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
            || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
        {
            // The peer owns these upgrade headers; accepting a non-WebSocket
            // response would feed HTTP bytes into the frame decoder. Preserve
            // the existing handshake rejection and record only match flags.
            return Err(Error::Handshake {check:"websocket_upgrade_headers",details:serde_json::json!({
                "connection_upgrade":header_has_token(headers,header::CONNECTION,"upgrade"),
                "upgrade_websocket":header_has_token(headers,header::UPGRADE,"websocket"),
                "accept_matches":headers.get(header::SEC_WEBSOCKET_ACCEPT).and_then(|v|v.to_str().ok())==Some(expected_accept.as_str()),
                "unexpected_subprotocol":headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL),
                "unexpected_extensions":headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS),
            })});
        }

        let upgraded = response
            .upgrade()
            .await
            .map_err(|source| Error::Http {operation:"upgrade", source:source.without_url()})?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_EVENT_BYTES))
            .max_frame_size(Some(MAX_EVENT_BYTES));
        Ok(WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await)
    })
    .await
    .map_err(|_| Error::Timeout {operation:"connect", millis:CONNECT_TIMEOUT.as_millis() as u64})?
    }

    fn header_has_token(
        headers: &header::HeaderMap,
        name: header::HeaderName,
        token: &str,
    ) -> bool {
        headers.get_all(name).iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value
                    .split(',')
                    .any(|candidate| candidate.trim().eq_ignore_ascii_case(token))
            })
        })
    }

    pub(crate) async fn send(
        socket: &mut (impl Sink<Message, Error = WsError> + Unpin),
        raw: String,
    ) -> Result<(), Error> {
        timeout(IDLE_TIMEOUT, socket.send(Message::Text(raw.into())))
            .await
            .map_err(|_| Error::Timeout {
                operation: "write",
                millis: IDLE_TIMEOUT.as_millis() as u64,
            })?
            .map_err(|source| Error::WebSocket {
                operation: "write",
                source,
            })
    }

    pub(crate) async fn receive(
        socket: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
    ) -> Result<(Value, usize), Error> {
        timeout(IDLE_TIMEOUT, receive_unbounded(socket))
            .await
            .map_err(|_| Error::Timeout {
                operation: "read",
                millis: IDLE_TIMEOUT.as_millis() as u64,
            })?
    }

    pub(crate) async fn receive_unbounded(
        socket: &mut (impl Stream<Item = Result<Message, WsError>> + Unpin),
    ) -> Result<(Value, usize), Error> {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(raw))) => {
                    let value = serde_json::from_str(&raw)?;
                    return Ok((value, raw.len()));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Err(source)) => {
                    return Err(Error::WebSocket {
                        operation: "read",
                        source,
                    })
                }
                Some(Ok(Message::Close(frame))) => {
                    return Err(Error::PeerClose {
                        code: frame.as_ref().map(|f| u16::from(f.code)),
                        reason: frame.as_ref().map(|f| f.reason.to_string()),
                    })
                }
                None => return Err(Error::StreamEnd),
                Some(Ok(_)) => {
                    return Err(protocol_error(
                        "unsupported_websocket_frame",
                        serde_json::json!({}),
                    ))
                }
            }
        }
    }

    #[track_caller]
    pub(crate) fn protocol_fault() -> Error {
        protocol_error("protocol_shape_or_state", serde_json::json!({}))
    }

    #[track_caller]
    pub(crate) fn protocol_error(check: &'static str, details: Value) -> Error {
        Error::protocol(check, false, details)
    }
}
