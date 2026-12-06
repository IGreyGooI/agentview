//! Local observations on the existing server-event channel, never model input.

use super::{error::Error, media::MediaEventsSender};
use crate::component::execution::ReactionPortFault;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
static NEXT_DIAGNOSTIC: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(super) struct Diagnostics(Arc<Mutex<State>>);
struct State {
    connection_id: u64,
    events: Option<MediaEventsSender>,
    provider_session_id: Option<String>,
    active_response_id: Option<String>,
    source: Value,
    ended: bool,
    first_fault: Option<ReactionPortFault>,
}

impl Diagnostics {
    pub(super) fn new(events: Option<MediaEventsSender>) -> Self {
        Self(Arc::new(Mutex::new(State {
            connection_id: NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed),
            events,
            provider_session_id: None,
            active_response_id: None,
            source: json!({}),
            ended: false,
            first_fault: None,
        })))
    }
    pub(super) fn connection_id(&self) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_id
    }
    pub(super) fn received(&self, event: &Value) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // Source correlation describes this received event even if admission
        // rejects its owner. It must not replace the admitted active response.
        state.source = json!({
            "source_event_type":bounded(event["type"].as_str(),128),
            "source_event_id":bounded(event["event_id"].as_str(),256),
            "source_response_id":bounded(event["response_id"].as_str().or_else(||event["response"]["id"].as_str()),256),
            "source_item_id":bounded(event["item_id"].as_str().or_else(||event["item"]["id"].as_str()),256),
        });
        if event["type"] == "session.created" {
            state.provider_session_id = bounded(event["session"]["id"].as_str(), 256);
        }
    }
    pub(super) fn admitted(&self, event: &Value) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match event["type"].as_str() {
            Some("response.created") => {
                state.active_response_id = bounded(event["response"]["id"].as_str(), 256)
            }
            Some("response.done") => state.active_response_id = None,
            _ => {}
        }
    }
    pub(super) fn report(&self, error: &Error) {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut event = state.enrich(error.fields());
        event["type"] = json!("agentview.provider_error");
        event["terminal"] = json!(false);
        event["clean"] = json!(false);
        tracing::info!(event="qwen_provider_error",diagnostic=%event);
        if let Some(events) = &state.events {
            events.publish_server_event(Arc::new(event));
        }
    }
    pub(super) fn finish(&self, error: Error) -> ReactionPortFault {
        let fault = error.fault();
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // The socket owner is the only writer of terminal state. A later
        // cleanup/channel error is a consequence of that first typed failure;
        // never replace it or attribute it to a peer disconnect.
        if let Some(first) = state.first_fault {
            return first;
        }
        if !state.ended {
            if matches!(
                &error,
                Error::Json(_)
                    | Error::PeerClose { .. }
                    | Error::StreamEnd
                    | Error::WebSocket { .. }
                    | Error::Http { .. }
                    | Error::Timeout { .. }
                    | Error::LocalShutdown
                    | Error::InternalChannelClosed
            ) {
                state.source = json!({});
            }
            state.ended = true;
            state.first_fault = Some(fault);
            state.publish_end(Arc::new(error));
        }
        fault
    }
}
impl State {
    fn enrich(&self, mut event: Value) -> Value {
        event["diagnostic_id"] = json!(NEXT_DIAGNOSTIC.fetch_add(1, Ordering::Relaxed));
        event["connection_id"] = json!(self.connection_id);
        event["provider_session_id"] = json!(self.provider_session_id);
        event["active_response_id"] = json!(self.active_response_id);
        event
            .as_object_mut()
            .unwrap()
            .extend(self.source.as_object().unwrap().clone());
        event
    }
    fn publish_end(&self, error: Arc<Error>) {
        let clean = matches!(&*error, Error::LocalShutdown);
        let mut event = self.enrich(error.fields());
        event["terminal"] = json!(!clean);
        event["clean"] = json!(clean);
        event
            .as_object_mut()
            .unwrap()
            .extend(self.source.as_object().unwrap().clone());
        // Generic text ports have no media subscriber. The same sanitized
        // source projection remains available through structured tracing.
        tracing::info!(event="qwen_connection_end",diagnostic=%event);
        if let Some(events) = &self.events {
            if !clean {
                event["type"] = json!("agentview.provider_error");
                events.publish_server_event(Arc::new(event.clone()));
            }
            event["type"] = json!("agentview.transport_terminated");
            events.publish_server_event(Arc::new(event));
            events.terminate(error);
        }
    }
}
impl Drop for State {
    fn drop(&mut self) {
        // Dropping a cancelled owner can end the channel without a returned
        // transport error. Report that local lifecycle fact; it is not evidence
        // that the remote endpoint closed the connection.
        if !self.ended {
            self.source = json!({});
            self.publish_end(Arc::new(Error::InternalChannelClosed));
        }
    }
}
pub(super) fn bounded(text: Option<&str>, limit: usize) -> Option<String> {
    text.map(|text| text.chars().take(limit).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::execution::{
        ReactionPortFaultCode as Code, ReactionPortFaultReason as Reason,
    };
    use std::time::Duration;
    #[tokio::test]
    async fn nonterminal_report_keeps_publisher_live_and_first_terminal_wakes_retained_subscribers()
    {
        let (sender, mut media) = MediaEventsSender::new();
        let mut raw = media.subscribe_server_events();
        let diagnostics = Diagnostics::new(Some(sender.clone()));
        diagnostics.report(&Error::Limit {
            name: "preflight_bytes",
            limit: 10,
            observed: 11,
            fault: ReactionPortFault::retryable(Code::Limit, Reason::RequestPreparation),
        });
        let observed = raw.next_event().await.unwrap();
        assert_eq!(observed["terminal"], false);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), media.next_event())
                .await
                .is_err()
        );
        let error = Error::protocol("actual_local_failure", true, json!({}));
        let expected = error.fault();
        assert_eq!(diagnostics.finish(error), expected);
        assert_eq!(
            diagnostics.finish(Error::LocalShutdown),
            expected,
            "later cleanup cannot overwrite the first cause"
        );
        assert_eq!(
            raw.next_event().await.unwrap()["type"],
            "agentview.provider_error"
        );
        assert_eq!(
            raw.next_event().await.unwrap()["type"],
            "agentview.transport_terminated"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), raw.next_event())
                .await
                .unwrap()
                .unwrap_err(),
            expected
        );
        assert_eq!(media.next_event().await.unwrap_err(), expected);
        drop(sender);
    }
    #[tokio::test]
    async fn successful_local_shutdown_is_clean_and_owner_drop_has_an_explicit_local_cause() {
        for normal in [false, true] {
            let (sender, media) = MediaEventsSender::new();
            let mut raw = media.subscribe_server_events();
            let diagnostics = Diagnostics::new(Some(sender));
            if normal {
                diagnostics.finish(Error::LocalShutdown);
            }
            drop(diagnostics);
            let first = raw.next_event().await.unwrap();
            if normal {
                assert_eq!(first["type"], "agentview.transport_terminated");
                assert_eq!(first["clean"], true);
                assert_eq!(first["terminal"], false);
            } else {
                assert_eq!(first["type"], "agentview.provider_error");
                assert_eq!(first["cause"], "internal_channel_closed");
                assert_eq!(first["origin"], "local");
            }
        }
    }
}
