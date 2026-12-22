//! Alibaba Cloud Qwen Realtime WebSocket text, tools and audio.

mod audio;
mod diagnostics;
mod error;
pub(crate) mod media;
mod output;
mod request;
mod text;
pub(crate) mod transport;
pub(crate) mod voice_application;
mod voiceprint;
mod wire_observation;

use std::{
    collections::{HashSet, VecDeque},
    num::{NonZeroU128, NonZeroU64},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::Poll,
};

use async_trait::async_trait;
use futures::{future::BoxFuture, stream, FutureExt};
use reqwest::{header::HeaderValue, Client};
use serde_json::Value;
use tokio::sync::watch;
use url::{Host, Url};

use crate::{
    component::execution::{
        ContextWindow, Frame, FrameBasis, FrameCapabilities, FrameConstraints, FrameProfile,
        FrameRevision, ProviderFact, ProviderFactStream, ReactionPort, ReactionPortFault as Fault,
        ReactionPortFaultCode as Code, ReactionPortFaultKind, ReactionPortFaultReason as Reason,
        SubmitFault, TargetDeclaration, TargetEpoch, TargetIdentity,
    },
    transcript::{AssistantTextStatus, CanonicalInputItem},
};

pub use audio::{
    QwenRealtimeAudioEvent, QwenRealtimeResponseStatus, QWEN_REALTIME_INPUT_SAMPLE_RATE_HZ,
    QWEN_REALTIME_MAX_INPUT_CHUNK_BYTES, QWEN_REALTIME_OUTPUT_SAMPLE_RATE_HZ,
};
use diagnostics::Diagnostics;
use error::Error;
use media::Media;
pub use media::{QwenRealtimeMediaEvents, QwenRealtimeMediaInput, QwenRealtimeServerEvents};
use output::{Decoder, ResponseCreatedAction};
pub use text::{QwenRealtimeTextReply, QwenRealtimeTextTurn};
pub use voice_application::{QwenRealtimeVoiceApplication, QwenRealtimeVoiceInput};
pub use voiceprint::QwenRealtimeVoiceprintAudioUrl;
use wire_observation::{ObservedSocket as Socket, WireObserver};
pub use wire_observation::{QwenRealtimeWireDirection, QwenRealtimeWireEvent};

use super::ModelSpec;

const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_TEXT_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
static NEXT_CONTEXT_RESPONSE: AtomicU64 = AtomicU64::new(1);
const MAX_PENDING_CONTEXT_CUES: usize = 16;
const MAX_RETIRED_RESPONSES: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Text,
    ManualAudio,
    SmartTurnV2,
}

impl Mode {
    fn audio(self) -> bool {
        self != Self::Text
    }
}

/// Invalid local configuration, with no URL or credential in the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum QwenRealtimeConfigError {
    #[error("Qwen Realtime requires a wss endpoint or a ws endpoint on loopback")]
    InvalidEndpoint,
    #[error("Qwen Realtime endpoint model query does not match the configured model")]
    ModelMismatch,
    #[error("Qwen Realtime API key is empty or invalid")]
    InvalidApiKey,
    #[error("Qwen Realtime client initialization failed")]
    TransportInitialization,
    #[error("Qwen Realtime target initialization failed")]
    TargetInitialization,
    #[error("Qwen Realtime voiceprint audio requires an HTTP or HTTPS fetch URL")]
    InvalidVoiceprintAudioUrl,
}

/// A Frame-native port that retains its WebSocket across compatible reactions.
///
/// The runtime receives deltas and structured native tool calls as they are
/// admitted. The next Frame supplies tool results and the latest Component view
/// on the same session.
pub struct QwenRealtimeProvider {
    endpoint: Url,
    authorization: HeaderValue,
    client: Client,
    model: ModelSpec,
    identity: TargetIdentity,
    epoch: TargetEpoch,
    profile: FrameProfile,
    retained: Option<Retained>,
    terminal: Option<Fault>,
    media: Option<Media>,
    mode: Mode,
    follow_up: bool,
    context_only_tools: HashSet<String>,
    context_frame_pending: bool,
    voiceprint_audio_urls: Vec<QwenRealtimeVoiceprintAudioUrl>,
    retain_text_conversation: bool,
    session_id: watch::Sender<Option<String>>,
    wire_observer: Option<Arc<WireObserver>>,
}

impl QwenRealtimeProvider {
    /// The endpoint can include a matching `model` query, or the client will add it.
    pub fn new(
        endpoint: &str,
        api_key: &str,
        model: ModelSpec,
    ) -> Result<Self, QwenRealtimeConfigError> {
        let endpoint = http_endpoint(endpoint, &model)?;
        if api_key.is_empty() || api_key.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(QwenRealtimeConfigError::InvalidApiKey);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| QwenRealtimeConfigError::InvalidApiKey)?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| QwenRealtimeConfigError::TransportInitialization)?;
        let mut identity = [0; 16];
        getrandom::fill(&mut identity)
            .map_err(|_| QwenRealtimeConfigError::TargetInitialization)?;
        let identity = NonZeroU128::new(u128::from_ne_bytes(identity))
            .map(TargetIdentity::new)
            .ok_or(QwenRealtimeConfigError::TargetInitialization)?;
        let profile = FrameProfile::new(
            FrameConstraints {
                max_frame_bytes: MAX_REQUEST_BYTES,
                max_component_bytes: 2 * 1024 * 1024,
                context_window: ContextWindow::Tokens(model.context_window_tokens()),
                reserved_output_tokens: None,
            },
            FrameCapabilities::new(true)
                .with_native_tool_calls(true)
                .with_text_delta_output(true),
        );
        Ok(Self {
            endpoint,
            authorization,
            client,
            model,
            identity,
            epoch: TargetEpoch::new(NonZeroU64::MIN),
            profile,
            retained: None,
            terminal: None,
            media: None,
            mode: Mode::Text,
            follow_up: false,
            context_only_tools: HashSet::new(),
            context_frame_pending: false,
            voiceprint_audio_urls: Vec::new(),
            retain_text_conversation: false,
            session_id: watch::channel(None).0,
            wire_observer: None,
        })
    }

    /// Retain the text WebSocket across request-only context and native tools.
    /// Temporary items are deleted and acknowledged after each response. A
    /// refused or unconfirmed cleanup preserves the completed answer and lets
    /// the next ordinary Frame use the existing full-replay behavior.
    /// This opt-in does not change either audio mode or the default text port.
    pub fn with_retained_text_conversation(mut self) -> Self {
        self.retain_text_conversation = true;
        self
    }

    /// Return these native tool receipts without starting another voice reply.
    ///
    /// This is an explicit Smart Turn v2 policy for actions such as delivering
    /// a document to another client. The real call-bound ToolOutput and current
    /// Frame are still sent and acknowledged. A batch containing any ordinary
    /// tool or non-tool input keeps normal continuation. Manual audio and text
    /// mode keep their existing behavior. Names come from application config,
    /// never from tool arguments or tool-result content.
    pub fn with_context_only_tools(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.context_only_tools = names.into_iter().map(Into::into).collect();
        self
    }

    /// Observe the most recent actual session.created.session.id.
    /// The last value remains available after close or continuity loss, so an
    /// application can correlate the request it just completed. It does not
    /// attest that the socket is still open. A fresh connection replaces it.
    pub fn subscribe_session_id(&self) -> watch::Receiver<Option<String>> {
        self.session_id.subscribe()
    }

    /// Observe original JSON text on each subsequently opened WebSocket.
    ///
    /// Text, tool and audio modes use the same hook. Each message is observed
    /// once at the socket, with its connection ID and a sequence shared by both
    /// directions. Incoming text is observed before JSON parsing or protocol
    /// admission. Local Application events use their existing subscriptions.
    ///
    /// The callback borrows the original text and must remain bounded and
    /// nonblocking. Copy it into an application-owned queue for file I/O.
    /// Its panic is contained so observations cannot interrupt the conversation.
    /// Capturing is disabled by default and copies no message text when disabled.
    pub fn with_wire_observer(
        mut self,
        observer: impl for<'a> Fn(QwenRealtimeWireEvent<'a>) + Send + Sync + 'static,
    ) -> Self {
        self.wire_observer = Some(Arc::new(observer));
        self
    }

    /// Configure one target speaker sample for native Qwen Smart Turn enhancement.
    ///
    /// Qwen fetches the recording from the first session update and focuses
    /// duplex input on that speaker. Registration runs asynchronously and its
    /// raw server events report success/failure while microphone input continues.
    /// Configure this before mounting `QwenRealtimeVoiceApplication`.
    pub fn with_voiceprint_audio_url(self, reference: QwenRealtimeVoiceprintAudioUrl) -> Self {
        self.with_voiceprint_audio_urls([reference])
    }

    /// Configure samples in order for the first Smart Turn session update.
    /// Qwen accepts five URLs. It fetches those samples while microphone input
    /// continues, and an empty list leaves speaker enhancement unconfigured.
    pub fn with_voiceprint_audio_urls(
        mut self,
        references: impl IntoIterator<Item = QwenRealtimeVoiceprintAudioUrl>,
    ) -> Self {
        self.voiceprint_audio_urls = references.into_iter().take(5).collect();
        self
    }

    /// Enables a single long-lived voice reaction. The media host supplies
    /// utterances while Application renders the view and dispatches tools.
    pub fn with_audio(mut self) -> (Self, QwenRealtimeMediaInput, QwenRealtimeMediaEvents) {
        let (media, input, events) = Media::new(Mode::ManualAudio);
        self.media = Some(media);
        self.mode = Mode::ManualAudio;
        (self, input, events)
    }

    fn connect(&self) -> BoxFuture<'static, Result<Socket, Fault>> {
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let authorization = self.authorization.clone();
        let observer = self.wire_observer.clone();
        let diagnostics = Diagnostics::new(self.media.as_ref().map(Media::event_sender));
        async move {
            match transport::observed::connect(&client, &endpoint, authorization).await {
                Ok(socket) => Ok(Socket::with_diagnostics(socket, observer, diagnostics)),
                Err(error) => Err(diagnostics.finish(error)),
            }
        }
        .boxed()
    }

    fn lose_continuity(&mut self) {
        self.retained = None;
        if let Some(epoch) = self.epoch.get().checked_add(1) {
            self.epoch = TargetEpoch::new(epoch);
        } else {
            self.terminal = Some(Fault::terminal(Code::Internal, Reason::Declaration));
        }
    }
}

fn http_endpoint(endpoint: &str, model: &ModelSpec) -> Result<Url, QwenRealtimeConfigError> {
    use QwenRealtimeConfigError::{InvalidEndpoint, ModelMismatch};

    let mut url = Url::parse(endpoint).map_err(|_| InvalidEndpoint)?;
    let loopback = match url.host().ok_or(InvalidEndpoint)? {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(domain) => domain == "localhost",
    };
    let scheme = match url.scheme() {
        "wss" => "https",
        "ws" if loopback => "http",
        _ => return Err(InvalidEndpoint),
    };
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(InvalidEndpoint);
    }
    url.set_scheme(scheme).map_err(|_| InvalidEndpoint)?;
    let models: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key == "model")
        .collect();
    match models.as_slice() {
        [] => {
            url.query_pairs_mut().append_pair("model", model.id());
        }
        [(_, value)] if value == model.id() => {}
        _ => return Err(ModelMismatch),
    }
    Ok(url)
}

struct Session {
    socket: Socket,
    id: String,
    media: Option<Media>,
    frame: Option<FrameRevision>,
    pending_events: VecDeque<(Value, Option<FrameRevision>)>,
    retired_responses: VecDeque<String>,
    context_setup: bool,
    pending_context_cues: Vec<String>,
    retain_text_conversation: bool,
}

impl Session {
    fn retire_response(&mut self, response_id: String) {
        if response_id.is_empty() {
            return;
        }
        self.pending_events
            .retain(|(event, _)| Self::event_response_id(event) != Some(response_id.as_str()));
        self.retired_responses
            .retain(|existing| existing != &response_id);
        if self.retired_responses.len() == MAX_RETIRED_RESPONSES {
            self.retired_responses.pop_front();
        }
        self.retired_responses.push_back(response_id);
    }

    fn event_response_id(event: &Value) -> Option<&str> {
        event
            .get("response_id")
            .and_then(Value::as_str)
            .or_else(|| event["response"]["id"].as_str())
            .filter(|id| !id.is_empty())
    }

    fn is_retired_response_event(&self, event: &Value) -> bool {
        event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("response."))
            && Self::event_response_id(event)
                .is_some_and(|id| self.retired_responses.iter().any(|retired| retired == id))
    }

    fn has_buffered_response(&self) -> bool {
        self.pending_events.iter().any(|(event, _)| {
            event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("response."))
        })
    }

    fn retain_context_cue(&mut self, item_id: String) {
        // The same optional cue may reach a normal response boundary after an
        // earlier delete was refused. Keep ownership until its matching ACK;
        // repeated observations must not enqueue duplicate cleanup commands.
        if !self.pending_context_cues.contains(&item_id) {
            // Rejected cues can accumulate when more TaskCompleted controls
            // arrive before any real response ends. Bound only this bookkeeping:
            // evict its oldest observation, never a new generation or user input.
            if self.pending_context_cues.len() == MAX_PENDING_CONTEXT_CUES {
                self.pending_context_cues.remove(0);
                self.observe_context_refresh_rejected(
                    "cue_cleanup_tracking_evicted",
                    "conversation.item.deleted",
                );
            }
            self.pending_context_cues.push(item_id);
        }
    }

    fn observe_context_delete(&mut self, event: &Value) {
        if event["type"] == "conversation.item.deleted" {
            self.pending_context_cues
                .retain(|id| Some(id.as_str()) != event["item_id"].as_str());
        }
    }

    fn user_turn_owns_context_response(&self) -> bool {
        self.has_buffered_response()
            || self
                .media
                .as_ref()
                .is_some_and(|media| !media.context_response_available())
    }

    fn buffer_response_event(&mut self, event: Value) {
        // Why check: `retired_responses` records responses whose reaction has
        // already ended or been preempted. Trailing deltas or a delayed
        // `response.done` for a preempted response can arrive while the next
        // Frame awaits `session.updated` or `conversation.item.*` ACKs.
        // Buffering those retired events into `pending_events` would trick
        // `user_turn_owns_context_response()` into dropping our preempting
        // `response.create` and feed stale chunks into the next `Decoder`.
        // Observe-only and ignore retired events while keeping the socket live.
        if self.is_retired_response_event(&event) {
            if self.media.is_none() {
                tracing::warn!(
                    event = "qwen_stale_response_event_ignored",
                    provider_session_id = %self.id,
                    stale_response_id = Self::event_response_id(&event),
                    event_type = event["type"].as_str(),
                    "ignoring residual event for retired response during context ACK"
                );
            }
            return;
        }
        if event["type"] == "response.created" {
            if let Some(id) = Self::event_response_id(&event) {
                self.retired_responses.retain(|retired| retired != id);
            }
        }
        let frame = (event["type"] == "response.created")
            .then_some(self.frame)
            .flatten();
        self.pending_events.push_back((event, frame));
    }

    fn admit_context_event(
        &mut self,
        bytes: &mut ResponseBytes,
        event: Value,
        count: usize,
    ) -> Result<Value, Error> {
        self.socket.diagnostics().received(&event);
        let (event, count) = match &mut self.media {
            Some(media) => media.admit(event, count)?,
            None => (event, count),
        };
        let event = bytes.admit(event, count)?;
        self.observe_context_delete(&event);
        Ok(event)
    }

    fn poll_context_response_boundary(&mut self, bytes: &mut ResponseBytes) -> Result<bool, Error> {
        // PCM sent before the Frame may already have opened a turn at Qwen.
        // Consume ready VAD/response events before writing an optional cue or
        // its create command. Once voice owns the turn, keep its facts bound
        // to this Frame and defer the cue. Pending I/O does not delay voice.
        while !self.user_turn_owns_context_response()
            && !self
                .media
                .as_ref()
                .is_some_and(Media::has_pending_user_text)
        {
            let Some(event) =
                transport::observed::receive_unbounded(&mut self.socket).now_or_never()
            else {
                return Ok(false);
            };
            let (event, count) = event?;
            let event = self.admit_context_event(bytes, event, count)?;
            if event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("response."))
            {
                self.buffer_response_event(event);
            }
        }
        Ok(true)
    }

    fn observe_context_response(&self, revision: FrameRevision, requested: bool, reason: &str) {
        if let Some(media) = &self.media {
            let mut event = serde_json::json!({
                "type": if requested { "agentview.context_response_requested" } else { "agentview.context_response_skipped" },
                "provider_session_id": self.id,
                "frame_revision": format!("{revision:?}"),
            });
            event[if requested { "source" } else { "reason" }] = Value::String(reason.to_owned());
            media.publish_context_refresh_event(event);
        }
    }

    fn observe_context_refresh_rejected(&self, reason: &str, ack: &str) {
        if let Some(media) = &self.media {
            media.publish_context_refresh_event(serde_json::json!({
                "type": "agentview.context_refresh_rejected",
                "provider_session_id": self.id,
                "reason": reason,
                "ack": ack,
            }));
        }
    }
}

struct Retained {
    session: Session,
    revision: FrameRevision,
    output: Vec<CanonicalInputItem>,
}

fn context_only_receipts(
    replay: &[CanonicalInputItem],
    staged: &[CanonicalInputItem],
    names: &HashSet<String>,
) -> bool {
    // The runtime supplies closed, typed canonical call/result identities.
    // Do not infer policy from result JSON or let one silent receipt suppress
    // another ordinary action's continuation. Unknown calls/non-tool inputs
    // preserve generation; only an entirely opted-in result batch is silent.
    !staged.is_empty()
        && staged.iter().all(|item| {
            let CanonicalInputItem::ToolResult { call_id, .. } = item else {
                return false;
            };
            replay.iter().rev().find_map(|item| match item {
                CanonicalInputItem::ToolCall {
                    call_id: known,
                    name,
                    ..
                } if known == call_id => Some(names.contains(name)),
                _ => None,
            }) == Some(true)
        })
}

#[cfg(test)]
mod context_only_tests {
    use super::*;

    #[test]
    fn mixed_unknown_and_non_tool_inputs_keep_normal_generation() {
        let names = HashSet::from(["deliver_document".to_owned()]);
        let calls = [
            CanonicalInputItem::tool_call("document", "deliver_document", "{}").unwrap(),
            CanonicalInputItem::tool_call("lookup", "lookup_sources", "{}").unwrap(),
        ];
        let document = CanonicalInputItem::tool_result("document", "accepted").unwrap();
        let lookup = CanonicalInputItem::tool_result("lookup", "found").unwrap();
        let unknown = CanonicalInputItem::tool_result("unknown", "accepted").unwrap();
        assert!(context_only_receipts(
            &calls,
            std::slice::from_ref(&document),
            &names
        ));
        assert!(!context_only_receipts(
            &calls,
            &[document.clone(), lookup],
            &names
        ));
        assert!(!context_only_receipts(
            &calls,
            &[document.clone(), unknown],
            &names
        ));
        assert!(!context_only_receipts(&calls, &calls, &names));
        assert!(!context_only_receipts(&calls, &[], &names));
        assert!(!context_only_receipts(&calls, &[document], &HashSet::new()));
    }
}

#[async_trait]
impl ReactionPort for QwenRealtimeProvider {
    fn supports_context_refresh(&self) -> bool {
        self.mode == Mode::SmartTurnV2
    }
    fn declare(&mut self) -> Result<TargetDeclaration, Fault> {
        if let Some(fault) = self.terminal {
            return Err(fault);
        }
        Ok(match &self.retained {
            Some(retained) => TargetDeclaration::resume(retained.revision, self.profile.clone()),
            None => TargetDeclaration::full(self.identity, self.epoch, self.profile.clone()),
        })
    }

    async fn submit<'a>(&'a mut self, frame: Frame) -> Result<ProviderFactStream<'a>, SubmitFault> {
        frame.check_handoff_precondition(&self.declare()?)?;
        let ephemeral = !frame.submission().ephemeral().is_empty();
        if self.mode.audio() && matches!(frame.basis(), FrameBasis::Full) && self.retained.is_some()
        {
            // Full replay cannot reconstruct committed media held by the remote
            // session. Reject a replacement when that session is still needed.
            return Err(Fault::retryable(Code::Rejected, Reason::RequestPreparation).into());
        }
        if matches!(frame.basis(), FrameBasis::DeltaFrom(_))
            && ((!self.mode.audio() && ephemeral && !self.retain_text_conversation)
                || self
                    .retained
                    .as_ref()
                    .is_none_or(|retained| retained.output != frame.submission().replay()))
        {
            // The existing session cannot safely represent this exact input.
            // Ask the runtime to prepare a Full Frame without consuming receipts.
            if self.mode.audio() {
                let error = transport::observed::protocol_error(
                    "frame_replay_mismatch",
                    serde_json::json!({}),
                );
                let fault = error.fault();
                if let Some(retained) = &self.retained {
                    retained.session.socket.diagnostics().report(&error);
                }
                return Err(fault.into());
            }
            self.lose_continuity();
            return Err(SubmitFault::ContinuityChanged);
        }

        if self.mode.audio() && self.retained.is_none() && self.media.is_none() {
            return Err(Fault::terminal(Code::Unavailable, Reason::Declaration).into());
        }
        let commands = request::encode(
            &frame,
            MAX_REQUEST_BYTES,
            self.mode,
            &self.voiceprint_audio_urls,
        )?;
        let tool_feedback = self.follow_up || !frame.submission().staged_inputs().is_empty();
        let context_only_receipts = self.mode == Mode::SmartTurnV2
            && context_only_receipts(
                frame.submission().replay(),
                frame.submission().staged_inputs(),
                &self.context_only_tools,
            );
        let request_tool_response = tool_feedback && !context_only_receipts;
        let optional_context = self.context_frame_pending && !tool_feedback;
        let mut response_bytes = if self.mode.audio() {
            ResponseBytes::StreamingAudio
        } else {
            ResponseBytes::Text(0)
        };
        let fresh = if matches!(frame.basis(), FrameBasis::Full) {
            let mut socket = self.connect().await?;
            let diagnostics = socket.diagnostics();
            let created = response_bytes
                .receive(&mut socket)
                .await
                .map_err(|error| diagnostics.finish(error))?;
            diagnostics.received(&created);
            let id = session_id(&created, "session.created", self.model.id())
                .map_err(|error| diagnostics.finish(error))?
                .to_owned();
            self.session_id.send_replace(Some(id.clone()));
            Some((
                Session {
                    socket,
                    id,
                    media: None,
                    frame: None,
                    pending_events: VecDeque::new(),
                    retired_responses: VecDeque::new(),
                    context_setup: false,
                    pending_context_cues: Vec::new(),
                    retain_text_conversation: self.mode == Mode::Text
                        && self.retain_text_conversation,
                },
                created,
            ))
        } else {
            None
        };

        // The first poll that can send Frame content returns the fact stream
        // in the same poll. Preceding awaits only establish a WebSocket.
        let revision = frame.revision();
        let diagnostics = fresh
            .as_ref()
            .map(|(session, _)| session.socket.diagnostics())
            .or_else(|| {
                self.retained
                    .as_ref()
                    .map(|r| r.session.socket.diagnostics())
            });
        let mut fresh = fresh;
        let mut commands = Some(commands);
        let (mut started, first) = futures::future::poll_fn(|cx| {
            frame.check_handoff_precondition(&self.declare()?)?;
            self.follow_up = false;
            self.context_frame_pending = false;
            let retained = self.retained.take();
            let fresh = fresh.take().map(|(mut session, created)| {
                session.media = self.media.take();
                if let Some(media) = &mut session.media {
                    media.bind_diagnostics(session.socket.diagnostics());
                }
                (session, Some(created))
            });
            let (session, created) = fresh
                .or_else(|| retained.map(|retained| (retained.session, None)))
                .expect("validated Qwen session at handoff");
            let mut started = start_response(
                session,
                commands.take().expect("handoff polled once"),
                response_bytes,
                created,
                tool_feedback,
                request_tool_response,
                self.mode,
                revision,
                optional_context,
            )
            .boxed();
            let first = started.as_mut().poll(cx);
            Poll::Ready(Ok::<_, SubmitFault>((started, first)))
        })
        .await?;

        let pending = async move {
            match first {
                Poll::Ready(result) => result,
                Poll::Pending => started.as_mut().await,
            }
        }
        .boxed();
        let decoder = if self.mode.audio() {
            Decoder::with_audio(self.mode == Mode::SmartTurnV2)
        } else {
            Decoder::default()
        };
        let discard_session = !self.mode.audio() && ephemeral && !self.retain_text_conversation;
        let expect_immediate_response = self.mode != Mode::SmartTurnV2 || request_tool_response;
        let in_flight = InFlight {
            provider: self,
            diagnostics,
            pending: Some(pending),
            session: None,
            response_bytes,
            expect_immediate_response,
            revision,
            discard_session,
            decoder,
            output: Vec::new(),
            facts: VecDeque::new(),
            settled: false,
            ended_without_response: false,
            announced_frame: false,
            context_boundary: false,
            transient: Vec::new(),
            context_cue: None,
        };
        Ok(Box::pin(stream::unfold(
            in_flight,
            |mut flight| async move { flight.next().await.map(|fact| (fact, flight)) },
        )))
    }

    async fn next_session_frame(&mut self, feedback_pending: bool) -> Result<bool, Fault> {
        if !self.mode.audio() {
            return Ok(false);
        }
        let retained = self
            .retained
            .as_mut()
            .ok_or_else(transport::observed::protocol_fault)?;
        if let Some(media) = &mut retained.session.media {
            media.settle_text_turn();
            media.prepare_text_frame();
        }
        if feedback_pending
            || retained
                .output
                .iter()
                .any(|item| matches!(item, CanonicalInputItem::ToolCall { .. }))
        {
            self.follow_up = true;
            return Ok(true);
        }
        let session = &mut retained.session;
        if self.mode == Mode::SmartTurnV2 {
            // Install the next Frame before forwarding any queued microphone audio.
            return Ok(!session
                .media
                .as_ref()
                .expect("voice session has media")
                .is_finished());
        }
        let result = session
            .media
            .as_mut()
            .expect("voice session has media")
            .wait_for_turn(&mut session.socket)
            .await;
        let result = result.map_err(|error| session.socket.diagnostics().finish(error));
        if let Err(fault) = result {
            self.terminal = Some(Fault::terminal(fault.code(), fault.reason()));
        }
        result
    }

    async fn finish_session(&mut self) {
        if self.mode.audio() && self.media.is_none() {
            self.shutdown().await;
            self.terminal
                .get_or_insert_with(|| Fault::terminal(Code::Unavailable, Reason::Declaration));
        }
    }

    async fn shutdown(&mut self) {
        if let Some(mut retained) = self.retained.take() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                retained.session.socket.close(None),
            )
            .await;
        }
    }
}

#[derive(Clone, Copy)]
enum ResponseBytes {
    Text(usize),
    StreamingAudio,
}

impl ResponseBytes {
    async fn receive(&mut self, socket: &mut Socket) -> Result<Value, Error> {
        let (event, bytes) = transport::observed::receive(socket).await?;
        socket.diagnostics().received(&event);
        self.admit(event, bytes)
    }

    fn admit(&mut self, event: Value, bytes: usize) -> Result<Value, Error> {
        // The provider sends voice incrementally over the same socket that
        // carries microphone input. Cumulative bytes can grow during valid
        // playback, so only text reactions enforce a total response budget.
        // The local text-byte limit currently fails this reaction; record its
        // name/count without changing that deferred business behavior.
        if let Self::Text(total) = self {
            let observed = total.saturating_add(bytes);
            *total = total
                .checked_add(bytes)
                .filter(|bytes| *bytes <= MAX_TEXT_RESPONSE_BYTES)
                .ok_or_else(|| Error::Limit {
                    name: "text_response_bytes",
                    limit: MAX_TEXT_RESPONSE_BYTES,
                    observed,
                    fault: Fault::retryable(Code::Limit, Reason::OutputLimit),
                })?;
        }
        if event["type"] == "error" {
            return Err(Error::PeerError {
                fault: output::server_error(&event["error"]),
                event,
            });
        }
        Ok(event)
    }
}

async fn start_response(
    mut session: Session,
    commands: request::Commands,
    mut bytes: ResponseBytes,
    created: Option<Value>,
    tool_feedback: bool,
    request_tool_response: bool,
    mode: Mode,
    revision: FrameRevision,
    optional_context: bool,
) -> Result<StartedResponse, Error> {
    let first_frame = created.is_some();
    if let (Some(media), Some(created)) = (&mut session.media, created) {
        media.observe(&created)?;
    }
    let (deferred_context, mut context_instruction) = session
        .media
        .as_mut()
        .map(|media| media.begin_context_frame(tool_feedback))
        .unwrap_or_default();
    let context_response = context_instruction.is_some();
    let mut user_text = session.media.as_mut().and_then(Media::take_prepared_text);
    session.context_setup = optional_context || deferred_context;
    transport::observed::send(&mut session.socket, commands.update).await?;
    let updated = match next_ack(
        &mut bytes,
        &mut session,
        "session.updated",
        None,
        optional_context,
    )
    .await?
    {
        Some(updated) => updated,
        None => {
            session.context_setup = false;
            if let Some(media) = &mut session.media {
                media.clear_preempting_response();
            }
            for request in context_instruction
                .take()
                .into_iter()
                .chain(user_text.take())
            {
                session.media.as_ref().expect("text media").fail_text(
                    request,
                    "context_rejected",
                    Fault::retryable(Code::Rejected, Reason::RequestPreparation),
                );
            }
            if context_response {
                session.observe_context_response(revision, false, "context_rejected");
            }
            let rejected_frame = session.frame;
            return Ok(StartedResponse {
                session,
                bytes,
                transient: Vec::new(),
                context_cue: None,
                started: true,
                rejected_frame,
                response_requested: false,
            });
        }
    };
    let modalities = updated["session"]["modalities"].as_array();
    let audio = session.media.is_some();
    let expected_modalities = modalities.is_some_and(|modes| {
        modes.len() == if audio { 2 } else { 1 }
            && modes.iter().any(|mode| mode == "text")
            && (!audio || modes.iter().any(|mode| mode == "audio"))
    });
    let turn_detection = &updated["session"]["turn_detection"];
    let expected_detection = if mode == Mode::SmartTurnV2 {
        turn_detection["type"] == "smart_turn_v2" || (!first_frame && turn_detection.is_null())
    } else {
        turn_detection.is_null()
    };
    // The provider owns the acknowledged configuration. With a mismatched
    // session or mode, sending microphone data could expose the Frame's input
    // to a different session or leave it waiting for a manual commit. Reject
    // initial exchange before forwarding its microphone input. During an
    // optional refresh, retain the established session and ignore only this
    // unconfirmed configuration instead of stopping accepted voice.
    if updated["session"]["id"] != session.id || !expected_modalities || !expected_detection {
        if optional_context {
            session.observe_context_refresh_rejected("configuration_ack", "session.updated");
            tracing::warn!(
                event = "qwen_context_refresh_rejected",
                reason = "configuration_ack",
                "optional context update ignored; voice continues"
            );
            let rejected_frame = session.frame;
            session.context_setup = false;
            if let Some(media) = &mut session.media {
                media.clear_preempting_response();
            }
            for request in context_instruction
                .take()
                .into_iter()
                .chain(user_text.take())
            {
                session.media.as_ref().expect("text media").fail_text(
                    request,
                    "context_rejected",
                    Fault::retryable(Code::Rejected, Reason::RequestPreparation),
                );
            }
            if context_response {
                session.observe_context_response(revision, false, "context_rejected");
            }
            return Ok(StartedResponse {
                session,
                bytes,
                transient: Vec::new(),
                context_cue: None,
                started: true,
                rejected_frame,
                response_requested: false,
            });
        }
        return Err(transport::observed::protocol_fault());
    }
    let mut rejected_items = 0usize;
    for item in commands.items {
        if create_item(&mut session, &mut bytes, item, optional_context)
            .await?
            .is_none()
        {
            rejected_items += 1;
        }
    }
    let has_buffered_response = session.has_buffered_response();
    if let Some(media) = session.media.as_mut().filter(|_| mode == Mode::ManualAudio) {
        if !tool_feedback && !has_buffered_response {
            if !media.wait_for_turn(&mut session.socket).await? {
                return Ok(StartedResponse {
                    session,
                    bytes,
                    transient: Vec::new(),
                    context_cue: None,
                    started: false,
                    rejected_frame: None,
                    response_requested: false,
                });
            }
            media.begin_turn();
        }
    }
    let mut transient = Vec::with_capacity(commands.ephemeral.len());
    for item in commands.ephemeral {
        let id = create_item(&mut session, &mut bytes, item, optional_context).await?;
        if id.is_none() {
            rejected_items += 1;
        }
        if let Some(id) = id.filter(|_| session.media.is_some() || session.retain_text_conversation)
        {
            transient.push(id);
        }
    }
    // The whole context Frame owns callbacks only after all its item ACKs.
    // Until then previously forwarded PCM may still start an old-Frame reply.
    session.frame = Some(revision);
    session.context_setup = false;
    if optional_context || deferred_context {
        // This writer owns each command/ACK boundary. Do not claim the task
        // snapshot reached the model if even one optional item was refused;
        // report incomplete delivery without interrupting the audio owner.
        if rejected_items == 0 {
            tracing::info!(event = "qwen_context_refresh_applied", provider_session_id = %session.id, frame_revision = ?revision, deferred_context,
                "requested context Frame acknowledged");
            if let Some(media) = &session.media {
                media.publish_context_refresh_event(serde_json::json!({
                    "type": "agentview.context_refresh_applied",
                    "provider_session_id": session.id,
                    // FrameRevision is deliberately opaque; retain its debug
                    // token solely for internal observation correlation.
                    "frame_revision": format!("{revision:?}"),
                }));
            }
        } else {
            tracing::warn!(
                event = "qwen_context_refresh_incomplete",
                rejected_items,
                "optional context items refused; voice continues"
            );
            if let Some(media) = &session.media {
                media.publish_context_refresh_event(serde_json::json!({
                    "type": "agentview.context_refresh_incomplete",
                    "provider_session_id": session.id,
                    "frame_revision": format!("{revision:?}"),
                    "rejected_items": rejected_items,
                }));
            }
        }
    }
    let ordinary_generation =
        (mode != Mode::SmartTurnV2 && !session.has_buffered_response()) || request_tool_response;
    if tool_feedback && !request_tool_response {
        // The application explicitly marked every correlated native call in
        // this batch as a context-only action. Its actual receipts have now
        // passed the ordinary item ACK boundary. Settle a waiting text caller
        // without creating speech; queued microphone/user/cue work keeps its
        // normal independent ownership and remains available below.
        if let Some(media) = &mut session.media {
            media.settle_context_only_tool_turn();
        }
    }
    // The server can accept user audio forwarded on the former Frame while
    // this context awaits its ACKs. A buffered automatic response or a live
    // utterance owns that turn; drop only this optional generation intent.
    let mut user_turn_won = context_response && session.user_turn_owns_context_response();
    let mut context_cue = None;
    let mut cue_rejected = false;
    let mut text_generation = false;
    if let Some(mut request) = user_text.take() {
        if session.user_turn_owns_context_response() {
            user_turn_won = true;
            session
                .media
                .as_mut()
                .expect("text media")
                .defer_text(request);
        } else {
            let item_id = match request.item_id.clone() {
                Some(id) => Some(id),
                None => {
                    let id = format!(
                        "msg_agentview_text_{}",
                        NEXT_CONTEXT_RESPONSE.fetch_add(1, Ordering::Relaxed)
                    );
                    let item = serde_json::json!({"type":"conversation.item.create", "item":{
                        "id":id, "type":"message", "role":"user",
                        "content":[{"type":"input_text", "text":request.text}],
                    }})
                    .to_string();
                    create_item(&mut session, &mut bytes, item, true).await?
                }
            };
            if let Some(item_id) = item_id {
                request.item_id = Some(item_id.clone());
                if session.user_turn_owns_context_response() {
                    user_turn_won = true;
                    // Audio accepted before this ACK owns the next automatic
                    // turn. Keep this exact acknowledged text item queued;
                    // sending it again would duplicate the user's input.
                    session
                        .media
                        .as_mut()
                        .expect("text media")
                        .defer_text(request);
                } else {
                    let event_id = format!(
                        "respond_{item_id}_{}",
                        NEXT_CONTEXT_RESPONSE.fetch_add(1, Ordering::Relaxed)
                    );
                    session
                        .media
                        .as_mut()
                        .expect("text media")
                        .begin_text_response(request, event_id.clone());
                    transport::observed::send(
                        &mut session.socket,
                        serde_json::json!({
                            "type":"response.create", "event_id":event_id,
                        })
                        .to_string(),
                    )
                    .await?;
                    text_generation = true;
                }
            } else {
                session.media.as_ref().expect("text media").fail_text(
                    request,
                    "item_rejected",
                    Fault::retryable(Code::Rejected, Reason::RequestPreparation),
                );
            }
        }
    }
    if let Some(mut instruction) = context_instruction.take() {
        // Voice/text admission advances independently while this Frame awaits
        // context ACKs. A replacement belongs to its captured old response and
        // user turn, so discard only its generation when newer input won here.
        user_turn_won |= session.poll_context_response_boundary(&mut bytes)?
            || session
                .media
                .as_ref()
                .is_some_and(|media| media.replacement_is_superseded(&instruction));
        if user_turn_won {
            session
                .media
                .as_mut()
                .expect("context media")
                .retain_context_response(instruction);
        } else if rejected_items > 0 {
            session.media.as_ref().expect("context media").fail_text(
                instruction,
                "context_incomplete",
                Fault::retryable(Code::Rejected, Reason::RequestPreparation),
            );
        } else {
            let cue = serde_json::json!({"type":"conversation.item.create", "item": {
                "type":"message", "role":"user",
                "content":[{"type":"input_text", "text":instruction.text}],
            }})
            .to_string();
            context_cue = create_item(&mut session, &mut bytes, cue, true).await?;
            cue_rejected = context_cue.is_none();
            user_turn_won = session.poll_context_response_boundary(&mut bytes)?
                || session
                    .media
                    .as_ref()
                    .is_some_and(|media| media.replacement_is_superseded(&instruction));
            if let Some(id) = &context_cue {
                if user_turn_won {
                    // The cue belongs only to this optional reply. If real speech
                    // wins its insertion race, retire it now instead of leaving a
                    // standing instruction in later user or scheduled turns.
                    delete_optional_context_item(&mut session, &mut bytes, id).await?;
                    context_cue = None;
                    session
                        .media
                        .as_mut()
                        .expect("context media")
                        .retain_context_response(instruction);
                } else {
                    transient.push(id.clone());
                    instruction.item_id = Some(id.clone());
                    context_instruction = Some(instruction);
                }
            } else {
                session.media.as_ref().expect("context media").fail_text(
                    instruction,
                    "instruction_rejected",
                    Fault::retryable(Code::Rejected, Reason::RequestPreparation),
                );
            }
        }
    }
    let optional_generation =
        context_response && rejected_items == 0 && !cue_rejected && !user_turn_won;
    let response_requested =
        text_generation || (!user_turn_won && (ordinary_generation || optional_generation));
    if response_requested && !text_generation {
        let event = if optional_generation {
            let event_id = format!(
                "context_response_{}",
                NEXT_CONTEXT_RESPONSE.fetch_add(1, Ordering::Relaxed)
            );
            if let Some(media) = &mut session.media {
                media.expect_context_response(
                    event_id.clone(),
                    session.id.clone(),
                    revision,
                    context_cue.clone(),
                );
                if let Some(instruction) = context_instruction.take() {
                    media.begin_text_response(instruction, event_id.clone());
                }
            }
            serde_json::json!({"type":"response.create", "event_id":event_id}).to_string()
        } else {
            r#"{"type":"response.create"}"#.to_owned()
        };
        transport::observed::send(&mut session.socket, event).await?;
    }
    if !response_requested {
        if let Some(media) = &mut session.media {
            media.clear_preempting_response();
        }
    }
    if context_response {
        session.observe_context_response(
            revision,
            response_requested && !cue_rejected,
            if user_turn_won {
                "user_turn"
            } else if rejected_items > 0 {
                "context_incomplete"
            } else if cue_rejected {
                "instruction_rejected"
            } else if ordinary_generation {
                "tool_continuation"
            } else {
                "explicit_context"
            },
        );
    }
    Ok(StartedResponse {
        session,
        bytes,
        transient,
        context_cue,
        started: true,
        rejected_frame: None,
        response_requested,
    })
}

async fn delete_optional_context_item(
    session: &mut Session,
    bytes: &mut ResponseBytes,
    id: &str,
) -> Result<(), Error> {
    transport::observed::send(
        &mut session.socket,
        serde_json::json!({
            "type":"conversation.item.delete", "item_id":id,
        })
        .to_string(),
    )
    .await?;
    let ack = next_ack(bytes, session, "conversation.item.deleted", None, true).await?;
    if !ack.is_some_and(|ack| ack["item_id"] == id) {
        session.retain_context_cue(id.to_owned());
        session
            .observe_context_refresh_rejected("cue_cleanup_pending", "conversation.item.deleted");
    }
    Ok(())
}

struct StartedResponse {
    session: Session,
    bytes: ResponseBytes,
    transient: Vec<String>,
    context_cue: Option<String>,
    started: bool,
    rejected_frame: Option<FrameRevision>,
    response_requested: bool,
}

async fn create_item(
    session: &mut Session,
    bytes: &mut ResponseBytes,
    item: String,
    optional: bool,
) -> Result<Option<String>, Error> {
    let envelope: Value = serde_json::from_str(&item)?;
    transport::observed::send(&mut session.socket, item).await?;
    let Some(ack) = next_ack(
        bytes,
        session,
        "conversation.item.created",
        Some(&envelope["item"]),
        optional,
    )
    .await?
    else {
        return Ok(None);
    };
    match ack["item"]["id"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => Ok(Some(id.to_owned())),
        None if optional => {
            // A malformed optional ACK does not establish a removable context
            // item. Omit only this item and keep the accepted microphone live.
            tracing::warn!(
                event = "qwen_context_refresh_rejected",
                reason = "item_ack",
                "optional context item ACK unusable; voice continues"
            );
            session.observe_context_refresh_rejected("item_ack", "conversation.item.created");
            Ok(None)
        }
        None => Err(transport::observed::protocol_fault()),
    }
}

async fn next_ack(
    bytes: &mut ResponseBytes,
    session: &mut Session,
    expected: &str,
    expected_item: Option<&Value>,
    optional: bool,
) -> Result<Option<Value>, Error> {
    loop {
        let (event, count) = transport::observed::receive(&mut session.socket).await?;
        // An invalid optional update is refused by the provider while the
        // WebSocket remains usable. Drop only that context command; never turn
        // its refusal into cancellation of the already accepted voice stream.
        if optional
            && event["type"] == "error"
            && event["error"]["type"] == "invalid_request_error"
            && session
                .media
                .as_ref()
                .is_none_or(|media| !media.owns_control_error(&event))
        {
            session.observe_context_refresh_rejected("invalid_request", expected);
            if let Some(media) = &session.media {
                media.observe_context_rejection(event);
            }
            tracing::warn!(
                event = "qwen_context_refresh_rejected",
                command = expected,
                "optional context command refused; voice continues"
            );
            return Ok(None);
        }
        let event = session.admit_context_event(bytes, event, count)?;
        match event["type"].as_str() {
            Some("conversation.item.created")
                if event["item"]["content"].as_array().is_some_and(|parts| {
                    parts.iter().any(|part| part["type"] == "input_audio")
                }) => {}
            Some(kind) if kind == expected => {
                // Automatic speech may create an assistant/tool item while a
                // client context item awaits ACK. That event cannot confirm
                // the client item; ignore it and retain the real ACK ordering.
                if expected_item.is_some_and(|item| {
                    ["type", "role", "id"]
                        .iter()
                        .any(|key| item[key].is_string() && event["item"][key] != item[key])
                }) {
                    continue;
                }
                return Ok(Some(event));
            }
            Some(kind)
                if (optional
                    || session.context_setup
                    || session.frame.is_some()
                    || !session.pending_events.is_empty())
                    && kind.starts_with("response.") =>
            {
                // Audio forwarded on the previous Frame or an implicitly
                // preempting response can emit model events while an update or
                // item create/delete ACK is in flight. Buffer active response
                // events so the next InFlight replays them in exact order.
                session.buffer_response_event(event);
            }
            Some("rate_limits.updated") => {}
            Some(kind) if session.media.is_some() && !kind.starts_with("response.") => {}
            _ => return Err(transport::observed::protocol_fault()),
        }
    }
}

fn media_event(kind: &str) -> bool {
    kind.starts_with("input_audio_buffer.")
        || kind.starts_with("conversation.item.input_audio_transcription.")
}

fn session_id<'a>(event: &'a Value, expected: &str, model: &str) -> Result<&'a str, Error> {
    if event["type"] != expected || event["session"]["model"] != model {
        return Err(transport::observed::protocol_fault());
    }
    event["session"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(transport::observed::protocol_fault)
}

struct InFlight<'a> {
    provider: &'a mut QwenRealtimeProvider,
    diagnostics: Option<Diagnostics>,
    pending: Option<BoxFuture<'static, Result<StartedResponse, Error>>>,
    session: Option<Session>,
    response_bytes: ResponseBytes,
    expect_immediate_response: bool,
    revision: FrameRevision,
    discard_session: bool,
    decoder: Decoder,
    output: Vec<CanonicalInputItem>,
    facts: VecDeque<ProviderFact>,
    settled: bool,
    ended_without_response: bool,
    announced_frame: bool,
    context_boundary: bool,
    transient: Vec<String>,
    context_cue: Option<String>,
}

impl InFlight<'_> {
    async fn next(&mut self) -> Option<Result<ProviderFact, Fault>> {
        if self.settled {
            return None;
        }
        match self.read_fact().await {
            Ok(Some(fact)) => Some(Ok(fact)),
            Ok(None) => {
                self.settled = true;
                if self.discard_session {
                    self.provider.lose_continuity();
                } else {
                    self.provider.context_frame_pending = self.context_boundary;
                    self.provider.retained = self.session.take().map(|session| Retained {
                        session,
                        revision: self.revision,
                        output: std::mem::take(&mut self.output),
                    });
                }
                None
            }
            Err(error) => {
                let fault = match &self.diagnostics {
                    Some(d) => d.finish(error),
                    None => error.fault(),
                };
                self.settled = true;
                self.provider.lose_continuity();
                if fault.kind() == ReactionPortFaultKind::Terminal {
                    self.provider.terminal = Some(fault);
                }
                Some(Err(fault))
            }
        }
    }

    async fn read_fact(&mut self) -> Result<Option<ProviderFact>, Error> {
        if let Some(pending) = self.pending.take() {
            let StartedResponse {
                session,
                bytes,
                transient,
                context_cue,
                started,
                rejected_frame,
                response_requested,
            } = pending.await?;
            self.session = Some(session);
            self.response_bytes = bytes;
            self.transient = transient;
            self.context_cue = context_cue;
            self.expect_immediate_response |= response_requested;
            if let Some(revision) = rejected_frame {
                self.revision = revision;
                self.facts
                    .push_back(ProviderFact::ContextRefreshRejected { revision });
            }
            if !started {
                self.ended_without_response = true;
                return Ok(Some(ProviderFact::ReactionCompleted { primary_text: None }));
            }
        }
        loop {
            if let Some(fact) = self.facts.pop_front() {
                match &fact {
                    ProviderFact::TextSealed { text, phase, .. } => {
                        self.output.push(CanonicalInputItem::AssistantText {
                            text: text.clone(),
                            phase: *phase,
                            status: AssistantTextStatus::Sealed,
                        });
                    }
                    ProviderFact::ToolCall { call, .. } => {
                        self.output.push(CanonicalInputItem::ToolCall {
                            call_id: call.call_id().to_owned(),
                            name: call.name().to_owned(),
                            raw_arguments: call.raw_arguments().to_owned(),
                        });
                    }
                    _ => {}
                }
                return Ok(Some(fact));
            }
            if self.decoder.is_complete() || self.ended_without_response {
                return Ok(None);
            }
            let session = self.session.as_mut().expect("response started");
            let (event, response_frame) = if let Some(event) = session.pending_events.pop_front() {
                event
            } else if let Some(media) = &mut session.media {
                let responding = self.expect_immediate_response || self.decoder.has_started();
                let (event, bytes) = media.receive(&mut session.socket, responding).await?;
                (self.response_bytes.admit(event, bytes)?, None)
            } else {
                (
                    self.response_bytes.receive(&mut session.socket).await?,
                    None,
                )
            };
            self.session
                .as_mut()
                .expect("live session")
                .observe_context_delete(&event);
            if event["type"] == "agentview.stale_response_event_ignored" {
                continue;
            }
            if event["type"] == "agentview.preempt_response" {
                let session = self.session.as_mut().expect("live session");
                if let Some(id) = event["response_id"].as_str() {
                    session.retire_response(id.to_owned());
                }
                if let Some(active_id) = self.decoder.response_id().map(str::to_owned) {
                    session.retire_response(active_id);
                }
                if self.decoder.has_started() || self.expect_immediate_response {
                    self.facts.extend(self.decoder.finish_preempted());
                    self.finish_post_response_cleanup().await?;
                    continue;
                }
                self.cleanup_context(true).await?;
                if !self
                    .session
                    .as_ref()
                    .expect("live session")
                    .pending_events
                    .is_empty()
                {
                    continue;
                }
                self.ended_without_response = true;
                self.context_boundary = true;
                return Ok(Some(ProviderFact::ContextRefreshRequested));
            }
            if event["type"] == "agentview.text_response_rejected" {
                self.expect_immediate_response = false;
                continue;
            }
            if event["type"] == "agentview.context_response_rejected" {
                if event["cancel_wait"] == true {
                    self.expect_immediate_response = false;
                    if let Some(id) = event["cue_item_id"].as_str() {
                        delete_optional_context_item(
                            self.session.as_mut().expect("live session"),
                            &mut self.response_bytes,
                            id,
                        )
                        .await?;
                        self.transient.retain(|item| item != id);
                        if self.context_cue.as_deref() == Some(id) {
                            self.context_cue = None;
                        }
                    }
                }
                continue;
            }
            if event["type"] == "agentview.context_refresh" {
                self.cleanup_context(true).await?;
                // Cleanup ACKs can race an automatic response too. Finish that
                // response on this Frame instead of abandoning its callbacks.
                if !self
                    .session
                    .as_ref()
                    .expect("live session")
                    .pending_events
                    .is_empty()
                {
                    continue;
                }
                self.ended_without_response = true;
                self.context_boundary = true;
                return Ok(Some(ProviderFact::ContextRefreshRequested));
            }
            if event["type"] == "agentview.input_finished" {
                self.ended_without_response = true;
                return Ok(Some(ProviderFact::ReactionCompleted { primary_text: None }));
            }
            if event["type"].as_str().is_some_and(media_event) {
                continue;
            }
            // Why check: A preempted or completed response's residual events
            // may arrive after `Session` already moved on to the next reaction.
            // Passing them into `Decoder` or `ResponseFrame` would trigger
            // `response_id_mismatch` or misattribute callbacks. Observe-only
            // and ignore retired response events without dropping continuity.
            if self
                .session
                .as_ref()
                .expect("live session")
                .is_retired_response_event(&event)
            {
                if let Some(session) = self.session.as_ref().filter(|s| s.media.is_none()) {
                    tracing::warn!(
                        event = "qwen_stale_response_event_ignored",
                        provider_session_id = %session.id,
                        stale_response_id = Session::event_response_id(&event),
                        event_type = event["type"].as_str(),
                        "ignoring residual event for retired response"
                    );
                }
                continue;
            }
            if event["type"] == "response.created" {
                match self.decoder.classify_response_created(&event)? {
                    ResponseCreatedAction::Duplicate(duplicate_id) => {
                        if let Some(session) = self.session.as_ref().filter(|s| s.media.is_none()) {
                            tracing::warn!(
                                event = "qwen_stale_response_event_ignored",
                                provider_session_id = %session.id,
                                stale_response_id = duplicate_id,
                                event_type = "response.created",
                                "ignoring duplicate response.created for active response"
                            );
                        }
                        continue;
                    }
                    ResponseCreatedAction::Preempt { preempted, next } => {
                        let next = next.to_owned();
                        let session = self.session.as_mut().expect("live session");
                        if session.media.is_none() {
                            tracing::warn!(
                                event = "qwen_response_preempted",
                                provider_session_id = %session.id,
                                preempted_response_id = %preempted,
                                response_id = %next,
                                "new response.created preempted open reaction without response.done"
                            );
                        }
                        session.retire_response(preempted);
                        session.retired_responses.retain(|id| id != &next);
                        let next_frame = response_frame.or(session.frame).or(Some(self.revision));
                        session.pending_events.push_front((event, next_frame));
                        self.facts.extend(self.decoder.finish_preempted());
                        self.finish_post_response_cleanup().await?;
                        continue;
                    }
                    ResponseCreatedAction::Start(started_id) => {
                        let started_id = started_id.to_owned();
                        self.session
                            .as_mut()
                            .expect("live session")
                            .retired_responses
                            .retain(|id| id != &started_id);
                    }
                }
            }
            if event["type"] == "response.created"
                && self.provider.mode == Mode::SmartTurnV2
                && !self.announced_frame
            {
                self.announced_frame = true;
                self.facts.push_back(ProviderFact::ResponseFrame {
                    revision: response_frame.unwrap_or(self.revision),
                });
            }
            let mut event = event;
            // A failed explicit text/cue is scoped to that one queued turn.
            // Media has already published its real terminal and receipt. Close
            // only this Frame's fact stream as interrupted so voice continues.
            if self
                .session
                .as_ref()
                .and_then(|session| session.media.as_ref())
                .is_some_and(|media| media.isolated_text_failure(&event))
            {
                event["response"]["status"] = Value::String("cancelled".into());
            }
            let admission = match event["type"].as_str() {
                Some("response.created") => Some(
                    serde_json::json!({"type":"response.created","response":{"id":event["response"]["id"]}}),
                ),
                Some("response.done") => Some(serde_json::json!({"type":"response.done"})),
                _ => None,
            };
            self.facts.extend(self.decoder.on_event(event)?);
            if let (Some(diagnostics), Some(event)) = (&self.diagnostics, admission) {
                diagnostics.admitted(&event);
            }
            if self.decoder.is_complete() {
                if let Some(done_id) = self.decoder.response_id().map(str::to_owned) {
                    self.session
                        .as_mut()
                        .expect("live session")
                        .retire_response(done_id);
                }
                self.finish_post_response_cleanup().await?;
            }
        }
    }

    async fn finish_post_response_cleanup(&mut self) -> Result<(), Error> {
        let cleanup = self.cleanup_context(false).await;
        if let Err(fault) = cleanup {
            // The provider owns these temporary item ACKs. An absent
            // delete ACK would leak this request's instructions into
            // later input. Keep this already generated answer, and
            // retire only continuity so the next normal Frame replays.
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.retain_text_conversation)
            {
                self.discard_session = true;
                if let Some(session) = &self.session {
                    session.socket.diagnostics().report(&fault);
                }
                tracing::warn!(
                    event = "qwen_text_context_cleanup_unconfirmed",
                    provider_session_id = self.session.as_ref().map(|s| s.id.as_str()),
                    code = ?fault.fault().code(),
                    reason = ?fault.fault().reason()
                );
            } else {
                return Err(fault);
            }
        }
        Ok(())
    }

    fn has_continuing_tool_calls(&self) -> bool {
        // Why check: A proactive response on a woken session (offline feedback
        // or scheduled notice) may own the session's ONLY `role: "user"` item
        // (`context_cue` / `spoken_items`). When that response emitted a native
        // tool call whose receipt triggers a follow-up `response.create`,
        // deleting that user cue at `response.done` before the tool
        // continuation runs leaves Qwen's conversation with zero user messages,
        // causing Qwen to reject `response.create` with `invalid_value` and
        // terminate the live session. Defer user-cue deletion until the
        // continuation completes with no further continuing tool calls.
        let continuing = |name: &str| {
            self.provider.mode != Mode::SmartTurnV2
                || !self.provider.context_only_tools.contains(name)
        };
        self.output.iter().any(
            |item| matches!(item, CanonicalInputItem::ToolCall { name, .. } if continuing(name)),
        ) || self.facts.iter().any(
            |fact| matches!(fact, ProviderFact::ToolCall { call, .. } if continuing(call.name())),
        )
    }

    async fn cleanup_context(&mut self, optional: bool) -> Result<(), Error> {
        let defer_user_cues = !optional && self.has_continuing_tool_calls();
        let session = self.session.as_mut().expect("live session");
        if !defer_user_cues {
            if let Some(media) = &mut session.media {
                self.transient.extend(media.take_spoken_items());
            }
        }
        // A failed optional delete or a deferred tool-continuation user cue
        // stays owned until the next ordinary reply settles without pending
        // tool calls. A silent context refresh is not a retry/recovery boundary.
        let pending_cues = if optional || defer_user_cues {
            Vec::new()
        } else {
            std::mem::take(&mut session.pending_context_cues)
        };
        let mut items = std::mem::take(&mut self.transient);
        if defer_user_cues {
            let owned_cue = self.context_cue.take();
            items.retain(|id| {
                let is_user_cue = owned_cue.as_deref() == Some(id.as_str())
                    || session
                        .media
                        .as_ref()
                        .is_some_and(|media| media.owns_context_cue(id));
                if is_user_cue {
                    session.retain_context_cue(id.clone());
                    false
                } else {
                    true
                }
            });
        } else {
            self.context_cue = None;
        }
        for id in &pending_cues {
            if !items.contains(id) {
                items.push(id.clone());
            }
        }
        let context_cleanup = !pending_cues.is_empty()
            || items.iter().any(|id| {
                session
                    .media
                    .as_ref()
                    .is_some_and(|media| media.owns_context_cue(id))
            });
        // An already forwarded user utterance may start its next automatic
        // response while proactive context/cue deletes await ACK. Buffer those
        // facts with this exact Frame; never terminate media or silently route
        // their native calls through the following render's callbacks.
        for id in items {
            transport::observed::send(
                &mut session.socket,
                serde_json::json!({
                    "type": "conversation.item.delete", "item_id": id
                })
                .to_string(),
            )
            .await?;
            let ack = next_ack(
                &mut self.response_bytes,
                session,
                "conversation.item.deleted",
                None,
                optional || context_cleanup || session.retain_text_conversation,
            )
            .await?;
            if !ack.as_ref().is_some_and(|ack| ack["item_id"] == id) {
                if context_cleanup {
                    if !pending_cues.contains(&id)
                        && session
                            .media
                            .as_ref()
                            .is_some_and(|media| media.owns_context_cue(&id))
                    {
                        session.retain_context_cue(id);
                    }
                    // A cue already held from an earlier refusal has reached
                    // its one ordinary cleanup boundary. If still unconfirmed,
                    // report and release bookkeeping rather than retrying it.
                    session.observe_context_refresh_rejected(
                        "cue_cleanup_unconfirmed",
                        "conversation.item.deleted",
                    );
                } else if session.retain_text_conversation || ack.is_some() {
                    return Err(transport::observed::protocol_fault());
                }
            }
        }
        Ok(())
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.provider.lose_continuity();
        }
    }
}
