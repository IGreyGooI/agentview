use super::*;
use crate::component::execution::ReactionPortFaultKind as Kind;
use std::{error::Error as StdError, io};
use tokio_tungstenite::tungstenite::error::{CapacityError, ProtocolError};

fn assert_mapping(error: &Error, kind: Kind, code: Code, reason: Reason) {
    let fault = Fault::from(error);
    assert_eq!(
        (fault.kind(), fault.code(), fault.reason()),
        (kind, code, reason)
    );
    assert_eq!(error.fault(), fault);
}

#[test]
fn handshake_status_retains_legacy_retry_and_rejection_categories() {
    for (status, kind, code, reason) in [
        (401, Kind::Terminal, Code::Rejected, Reason::Authentication),
        (403, Kind::Terminal, Code::Rejected, Reason::Authorization),
        (429, Kind::Retryable, Code::Unavailable, Reason::RateLimited),
        (500, Kind::Retryable, Code::Unavailable, Reason::Transport),
        (
            400,
            Kind::Retryable,
            Code::Rejected,
            Reason::UpstreamRejected,
        ),
    ] {
        let error = Error::HandshakeStatus {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
        };
        assert_mapping(&error, kind, code, reason);
        assert_eq!(error.fields()["http_status"], status);
        assert_eq!(error.fields()["origin"], "peer");
    }
    let error = Error::Handshake {
        check: "upgrade_headers",
        details: json!({"accept_header_present":false}),
    };
    assert_mapping(
        &error,
        Kind::Retryable,
        Code::Protocol,
        Reason::ResponseProtocol,
    );
    assert_eq!(error.fields()["check"], "upgrade_headers");
}

#[test]
fn websocket_variants_retain_the_original_fault_mapping_for_read_and_write() {
    for operation in ["read", "write_text"] {
        for (source, code, reason) in [
            (
                WsError::Capacity(CapacityError::MessageTooLong {
                    size: 9,
                    max_size: 8,
                }),
                Code::Limit,
                Reason::OutputLimit,
            ),
            (
                WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake),
                Code::Protocol,
                Reason::ResponseProtocol,
            ),
            (
                WsError::Utf8("private-utf8-frame".into()),
                Code::Protocol,
                Reason::ResponseProtocol,
            ),
            (
                WsError::Io(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "private-io-detail",
                )),
                Code::Unavailable,
                Reason::StreamTransport,
            ),
        ] {
            let error = Error::WebSocket { operation, source };
            assert_mapping(&error, Kind::Retryable, code, reason);
            assert_eq!(error.fields()["operation"], operation);
            assert!(!error.fields().to_string().contains("private-"));
        }
    }
}

#[test]
fn wire_json_and_typed_output_json_keep_different_retry_semantics_and_sources() {
    let wire_source = serde_json::from_str::<Value>("{private-wire-json").unwrap_err();
    let wire = Error::from(wire_source);
    assert_mapping(
        &wire,
        Kind::Retryable,
        Code::Protocol,
        Reason::ResponseProtocol,
    );
    assert!(
        StdError::source(&wire)
            .unwrap()
            .downcast_ref::<serde_json::Error>()
            .is_some()
    );

    let output_source = serde_json::from_value::<u64>(json!("private-output-body")).unwrap_err();
    let output = Error::OutputJson(output_source);
    assert_mapping(
        &output,
        Kind::Terminal,
        Code::Protocol,
        Reason::ResponseProtocol,
    );
    let original = StdError::source(&output)
        .unwrap()
        .downcast_ref::<serde_json::Error>()
        .unwrap();
    assert!(original.to_string().contains("private-output-body"));
    for error in [&wire, &output] {
        let fields = error.fields();
        assert_eq!(fields["cause"], "json_decode");
        assert!(fields["json_line"].is_u64());
        assert!(fields["json_column"].is_u64());
        assert!(!fields.to_string().contains("private-"));
    }
}

#[test]
fn limits_and_forwarded_port_failures_preserve_the_supplied_fault() {
    for fault in [
        Fault::retryable(Code::Limit, Reason::OutputLimit),
        Fault::terminal(Code::Rejected, Reason::Authentication),
    ] {
        let limit = Error::Limit {
            name: "received_bytes",
            limit: 8,
            observed: 9,
            fault,
        };
        assert_eq!(Fault::from(&limit), fault);
        assert_eq!(Fault::from(limit), fault);
        let forwarded = Error::Port(fault);
        assert_eq!(Fault::from(&forwarded), fault);
        assert_eq!(Fault::from(forwarded), fault);
    }
    let error = Error::Limit {
        name: "received_bytes",
        limit: 8,
        observed: 9,
        fault: Fault::retryable(Code::Limit, Reason::OutputLimit),
    };
    assert_eq!(error.fields()["details"], json!({"limit":8,"observed":9}));
}

#[test]
fn timeouts_and_connection_ends_preserve_their_existing_public_faults() {
    for (operation, reason) in [
        ("connect", Reason::Transport),
        ("read", Reason::StreamTimeout),
        ("write_text", Reason::StreamTimeout),
    ] {
        let error = Error::Timeout {
            operation,
            millis: 30000,
        };
        assert_mapping(&error, Kind::Retryable, Code::Unavailable, reason);
        assert_eq!(error.fields()["operation"], operation);
        assert_eq!(error.fields()["timeout_ms"], 30000);
    }
    for error in [
        Error::PeerClose {
            code: Some(1011),
            reason: Some("upstream restart".into()),
        },
        Error::StreamEnd,
        Error::InternalChannelClosed,
        Error::LocalShutdown,
    ] {
        assert_mapping(
            &error,
            Kind::Retryable,
            Code::Unavailable,
            Reason::StreamTransport,
        );
    }
}

#[test]
fn peer_error_projects_direct_and_response_terminal_codes_without_error_prose() {
    let fault = Fault::terminal(Code::Rejected, Reason::Authorization);
    for code in [json!("invalid_api_key"), json!(401)] {
        for nested in [false, true] {
            let peer = json!({
                "code":code, "type":"invalid_request_error", "message":"private-peer-prose",
                "body":"private-provider-body", "authorization":"Bearer private-credential",
            });
            let event = if nested {
                json!({"type":"response.done", "response":{"status_details":{"error":peer}}})
            } else {
                json!({"type":"error", "error":peer})
            };
            let error = Error::PeerError { fault, event };
            assert_eq!(Fault::from(&error), fault);
            let fields = error.fields();
            assert_eq!(fields["peer_error_code"], code);
            assert_eq!(fields["peer_error_type"], "invalid_request_error");
            assert!(!fields.to_string().contains("private-"));
        }
    }
    for unsafe_code in [
        json!({"private":"credential"}),
        json!(["private-credential"]),
        json!("Bearer private-credential"),
    ] {
        let error = Error::PeerError {
            fault,
            event: json!({"error":{"code":unsafe_code,"type":"Bearer private-credential"}}),
        };
        let fields = error.fields();
        assert!(fields["peer_error_code"].is_null());
        assert!(fields["peer_error_type"].is_null());
        assert!(!fields.to_string().contains("private"));
    }
}

#[test]
fn typed_sources_remain_inspectable_while_projection_excludes_raw_messages() {
    let error = Error::WebSocket {
        operation: "read",
        source: WsError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "private-socket-message",
        )),
    };
    let websocket = StdError::source(&error)
        .unwrap()
        .downcast_ref::<WsError>()
        .unwrap();
    let source = StdError::source(websocket)
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(source.kind(), io::ErrorKind::ConnectionReset);
    assert!(source.to_string().contains("private-socket-message"));
    let fields = error.fields();
    assert_eq!(fields["error_kind"], "io");
    assert_eq!(fields["io_kind"], "ConnectionReset");
    assert!(
        fields["error_chain"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["type"] == "io")
    );
    assert!(!fields.to_string().contains("private-socket-message"));

    let http_source = reqwest::Client::new()
        .get("http://[private-credential")
        .build()
        .unwrap_err();
    let error = Error::Http {
        operation: "connect",
        source: http_source,
    };
    assert_mapping(
        &error,
        Kind::Retryable,
        Code::Unavailable,
        Reason::Transport,
    );
    assert!(
        StdError::source(&error)
            .unwrap()
            .downcast_ref::<reqwest::Error>()
            .is_some()
    );
    assert!(!error.fields().to_string().contains("private-credential"));
}

#[test]
fn projection_retains_actionable_safe_os_protocol_and_source_location_facts() {
    let io = Error::WebSocket {
        operation: "read",
        source: WsError::Io(io::Error::from_raw_os_error(104)),
    };
    assert_eq!(io.fields()["os_code"], 104);
    assert!(
        io.fields()["io_kind"]
            .as_str()
            .is_some_and(|kind| !kind.is_empty())
    );
    let protocol = Error::WebSocket {
        operation: "read",
        source: WsError::Protocol(ProtocolError::InvalidOpcode(15)),
    };
    assert_eq!(protocol.fields()["error_kind"], "websocket_protocol");
    assert!(
        protocol.fields()["protocol_error"]
            .as_str()
            .is_some_and(|fact| fact.contains("InvalidOpcode") && fact.contains("15"))
    );
    let header = Error::WebSocket {
        operation: "read",
        source: WsError::Protocol(ProtocolError::InvalidHeader(Box::new(
            tokio_tungstenite::tungstenite::http::HeaderName::from_static(
                "private-credential-header",
            ),
        ))),
    };
    assert_eq!(header.fields()["protocol_error"], "InvalidHeader");
    assert!(
        !header
            .fields()
            .to_string()
            .contains("private-credential-header")
    );
    let error = Error::protocol(
        "final_transcript_matches_delta",
        true,
        json!({"delta_bytes":9,"final_bytes":12}),
    );
    assert_mapping(
        &error,
        Kind::Terminal,
        Code::Protocol,
        Reason::ResponseProtocol,
    );
    let fields = error.fields();
    assert_eq!(fields["check"], "final_transcript_matches_delta");
    assert!(
        fields["source_file"]
            .as_str()
            .unwrap()
            .ends_with("error/tests.rs")
    );
    assert!(fields["source_line"].as_u64().unwrap() > 0);
    assert_eq!(fields["details"], json!({"delta_bytes":9,"final_bytes":12}));
    let retryable = Error::protocol("response_identity", false, json!({}));
    assert_mapping(
        &retryable,
        Kind::Retryable,
        Code::Protocol,
        Reason::ResponseProtocol,
    );
}
