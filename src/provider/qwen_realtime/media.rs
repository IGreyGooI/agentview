use std::{
    collections::{HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch, OwnedSemaphorePermit};
use tokio::time::Instant;

use crate::component::execution::{
    FrameRevision, ReactionPortFault as Fault, ReactionPortFaultCode as Code,
    ReactionPortFaultReason as Reason,
};

use super::{
    audio::{AudioDecodeOutcome, AudioDecoder, QwenRealtimeAudioEvent, QwenRealtimeResponseStatus},
    error::Error,
    text::{
        ActiveTextTurn, ContextReplacementOrigin, TextCorrelations, TextRequest, MAX_TEXT_BYTES,
    },
    transport::observed as transport,
    Mode, QwenRealtimeTextReply, Socket,
};

const INPUT_CAPACITY: usize = 32;
const EVENT_CAPACITY: usize = 256;
const MAX_PENDING_TRANSCRIPTIONS: usize = 128;
const TRANSCRIPTION_DRAIN: Duration = Duration::from_secs(15);
const NOTICE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const ABANDONED_NOTICES: usize = 16;
const REPLACEMENT_CANCEL_PREFIX: &str = "context_replace_cancel_";

struct Notice {
    item_id: String,
    create_event_id: String,
    response_event_id: String,
    deadline: Instant,
    created: bool,
    requested: bool,
}

#[derive(Clone)]
struct ContextResponseRequest {
    event_id: String,
    provider_session_id: String,
    revision: FrameRevision,
    cue_item: Option<String>,
}

pub(crate) enum Input {
    Append(String),
    SetMuted(bool),
    Speak(SpokenText),
    UserText(TextRequest),
    RefreshContext,
    RefreshContextAndRespond(TextRequest),
    ReplaceContextResponse(ReplaceContextResponse),
    Commit,
    Clear,
    Interrupt(Interrupt),
    Finish,
}

enum TextControl {
    User(TextRequest),
    Context(TextRequest),
    Replace(ReplaceContextResponse),
}

pub(crate) struct ReplaceContextResponse {
    pub(crate) response_id: String,
    pub(crate) instruction: TextRequest,
    pub(crate) text_sequence: u64,
}

struct PendingContextReplacement {
    response_id: String,
    cancel_event_id: String,
    instruction: TextRequest,
    speech_sequence: u64,
    text_sequence: u64,
    response_sequence: u64,
}

pub(crate) struct SpokenText {
    pub(crate) text: String,
    _permit: OwnedSemaphorePermit,
}

impl SpokenText {
    pub(crate) fn new(text: String, permit: OwnedSemaphorePermit) -> Self {
        Self {
            text,
            _permit: permit,
        }
    }
}

pub(crate) struct Interrupt {
    pub(crate) response_id: String,
    pub(crate) result: oneshot::Sender<Result<bool, Fault>>,
}

/// Cloneable, bounded input to a mounted Qwen Realtime voice session.
#[derive(Clone)]
pub struct QwenRealtimeMediaInput {
    sender: mpsc::Sender<Input>,
    controls: Option<mpsc::Sender<TextControl>>,
    text_correlation: watch::Sender<Option<String>>,
    text_correlations: TextCorrelations,
}

impl QwenRealtimeMediaInput {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Input>) {
        let (sender, receiver) = mpsc::channel(INPUT_CAPACITY);
        let (text_correlation, _) = watch::channel(None);
        (
            Self {
                sender,
                controls: None,
                text_correlation,
                text_correlations: TextCorrelations::default(),
            },
            receiver,
        )
    }

    pub(crate) fn text_correlations(&self) -> (watch::Receiver<Option<String>>, TextCorrelations) {
        (
            self.text_correlation.subscribe(),
            self.text_correlations.clone(),
        )
    }

    /// Enqueues 16 kHz mono signed little-endian PCM16.
    pub async fn append_pcm16(&self, pcm16: &[u8]) -> Result<(), Fault> {
        self.send(Input::Append(super::audio::encode_pcm16(pcm16)?))
            .await
    }

    /// Marks the end of one utterance. The provider commits it and starts generation.
    pub async fn commit_input(&self) -> Result<(), Fault> {
        self.send(Input::Commit).await
    }

    /// Discards audio buffered locally or on the server for the next utterance.
    pub async fn clear_input(&self) -> Result<(), Fault> {
        self.send(Input::Clear).await
    }

    /// Ends input and requests graceful session completion after outstanding work.
    pub async fn finish(&self) -> Result<(), Fault> {
        self.send(Input::Finish).await
    }

    pub(crate) async fn send(&self, input: Input) -> Result<(), Fault> {
        let input = match (input, &self.controls) {
            (Input::UserText(text), Some(controls)) => {
                return controls
                    .send(TextControl::User(text))
                    .await
                    .map_err(|_| closed());
            }
            (Input::RefreshContextAndRespond(text), Some(controls)) => {
                return controls
                    .send(TextControl::Context(text))
                    .await
                    .map_err(|_| closed());
            }
            (Input::ReplaceContextResponse(request), Some(controls)) => {
                return controls
                    .send(TextControl::Replace(request))
                    .await
                    .map_err(|_| closed());
            }
            (input, _) => input,
        };
        self.sender.send(input).await.map_err(|_| closed())
    }
}

/// Receives PCM16, transcripts and other server events for one mounted session.
pub struct QwenRealtimeMediaEvents {
    typed: broadcast::Receiver<QwenRealtimeAudioEvent>,
    raw: broadcast::Receiver<Arc<Value>>,
    terminal: watch::Receiver<Option<Arc<super::error::Error>>>,
}

/// Provider-owned publishers for the shared voice transport contract.
#[derive(Clone)]
pub(crate) struct MediaEventsSender {
    typed: broadcast::Sender<QwenRealtimeAudioEvent>,
    raw: broadcast::Sender<Arc<Value>>,
    terminal: watch::Sender<Option<Arc<super::error::Error>>>,
}

impl MediaEventsSender {
    pub(crate) fn new() -> (Self, QwenRealtimeMediaEvents) {
        let (typed, events) = broadcast::channel(EVENT_CAPACITY);
        let (raw, server_events) = broadcast::channel(EVENT_CAPACITY);
        let (terminal, terminal_events) = watch::channel(None);
        (
            Self {
                typed,
                raw,
                terminal,
            },
            QwenRealtimeMediaEvents {
                typed: events,
                raw: server_events,
                terminal: terminal_events,
            },
        )
    }

    pub(super) fn terminate(&self, error: Arc<super::error::Error>) {
        // Keep the original typed cause for this session. A later publisher
        // drop must not mask it with generic StreamTransport. Queued events are
        // drained first; a replacement session has its own terminal channel.
        self.terminal.send_if_modified(|terminal| {
            if terminal.is_some() {
                return false;
            }
            *terminal = Some(error.clone());
            true
        });
    }
    pub(crate) fn publish(&self, event: QwenRealtimeAudioEvent) {
        let _ = self.typed.send(event);
    }

    pub(crate) fn publish_server_event(&self, event: Arc<Value>) {
        let _ = self.raw.send(event);
    }
}

/// An independent subscription to complete Qwen server events and local
/// `agentview.context_*` delivery observations and `agentview.provider_error` /
/// `agentview.transport_terminated` diagnostics. Local observations carry
/// correlation/status metadata and are never sent to the model. Failure events
/// preserve source and active-response IDs separately. Full wire capture remains
/// opt-in through the provider's existing wire observer.
pub struct QwenRealtimeServerEvents(
    broadcast::Receiver<Arc<Value>>,
    watch::Receiver<Option<Arc<super::error::Error>>>,
);

impl QwenRealtimeServerEvents {
    /// Receives the next complete JSON event. Reports lag if the reader falls behind.
    pub async fn next_event(&mut self) -> Result<Arc<Value>, Fault> {
        next_event(&mut self.0, &mut self.1).await
    }
}

impl QwenRealtimeMediaEvents {
    /// Receives a typed media event. Slow consumers receive a limit fault on lag.
    pub async fn next_event(&mut self) -> Result<QwenRealtimeAudioEvent, Fault> {
        next_event(&mut self.typed, &mut self.terminal).await
    }

    /// Receives the complete JSON event from the server, including vendor extensions.
    ///
    /// This bounded subscription reports lag. Content can include media and
    /// conversation data.
    pub async fn next_server_event(&mut self) -> Result<Arc<Value>, Fault> {
        next_event(&mut self.raw, &mut self.terminal).await
    }

    /// Subscribes to future server events independently of typed media playback.
    pub fn subscribe_server_events(&self) -> QwenRealtimeServerEvents {
        QwenRealtimeServerEvents(self.raw.resubscribe(), self.terminal.clone())
    }
}

async fn next_event<T: Clone>(
    events: &mut broadcast::Receiver<T>,
    terminal: &mut watch::Receiver<Option<Arc<super::error::Error>>>,
) -> Result<T, Fault> {
    loop {
        // The original terminal accompanies publisher shutdown. Drain accepted
        // media and the diagnostic before returning that same classification.
        match events.try_recv() {
            Ok(event) => return Ok(event),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                return Err(Fault::retryable(Code::Limit, Reason::OutputLimit))
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                return Err(terminal
                    .borrow()
                    .as_ref()
                    .map(|e| e.fault())
                    .unwrap_or_else(closed))
            }
            Err(broadcast::error::TryRecvError::Empty) => {}
        }
        if let Some(error) = terminal.borrow().as_ref() {
            return Err(error.fault());
        }
        tokio::select! {
            biased;
            event=events.recv() => return event.map_err(|error| match error {
                broadcast::error::RecvError::Closed => terminal.borrow().as_ref().map(|e|e.fault()).unwrap_or_else(closed),
                error => event_fault(error),
            }),
            changed=terminal.changed() => {
                if changed.is_err() { return Err(terminal.borrow().as_ref().map(|e|e.fault()).unwrap_or_else(closed)); }
            }
        }
    }
}
fn event_fault(error: broadcast::error::RecvError) -> Fault {
    match error {
        broadcast::error::RecvError::Closed => closed(),
        broadcast::error::RecvError::Lagged(_) => {
            Fault::retryable(Code::Limit, Reason::OutputLimit)
        }
    }
}

pub(crate) fn closed() -> Fault {
    Fault::retryable(Code::Unavailable, Reason::StreamTransport)
}

pub(super) struct Media {
    mode: Mode,
    diagnostics: Option<super::diagnostics::Diagnostics>,
    input: mpsc::Receiver<Input>,
    controls: mpsc::Receiver<TextControl>,
    controls_closed: bool,
    events: MediaEventsSender,
    decoder: AudioDecoder,
    pending_asr: HashSet<String>,
    buffered_bytes: usize,
    commit_pending: bool,
    awaiting_commit: bool,
    committed_turn: bool,
    waiting_for_interruption: bool,
    interrupt: Option<Interrupt>,
    context_replacement: Option<PendingContextReplacement>,
    replacement_commands: VecDeque<ReplaceContextResponse>,
    preempting_response: Option<String>,
    preempt_frame_pending: Option<String>,
    active_response: watch::Sender<Option<String>>,
    spoken: VecDeque<SpokenText>,
    spoken_items: Vec<String>,
    spoken_pending: bool,
    notice: Option<Notice>,
    abandoned_notices: VecDeque<Notice>,
    notice_cleanup: VecDeque<String>,
    notice_delete_events: VecDeque<(String, String)>,
    input_speech: bool,
    input_speech_item_id: Option<String>,
    awaiting_speech_response: bool,
    context_refresh_pending: bool,
    context_response_pending: VecDeque<TextRequest>,
    user_texts: VecDeque<TextRequest>,
    prepared_text: Option<TextRequest>,
    text_turn: Option<ActiveTextTurn>,
    text_correlation: watch::Sender<Option<String>>,
    text_correlations: TextCorrelations,
    received_text_sequence: u64,
    speech_sequence: u64,
    response_sequence: u64,
    text_cancelled_response: Option<String>,
    text_cancel_rejected_response: Option<String>,
    interrupt_for_text: bool,
    retired_text_creates: VecDeque<String>,
    context_generation_waiting: Option<String>,
    context_generations: VecDeque<ContextResponseRequest>,
    finished: bool,
}

impl Media {
    pub(super) fn new(mode: Mode) -> (Self, QwenRealtimeMediaInput, QwenRealtimeMediaEvents) {
        let (mut sender, input) = QwenRealtimeMediaInput::channel();
        let (controls, control_input) = mpsc::channel(INPUT_CAPACITY);
        sender.controls = Some(controls);
        let (events, media_events) = MediaEventsSender::new();
        let (active_response, _) = watch::channel(None);
        (
            Self {
                mode,
                diagnostics: None,
                input,
                controls: control_input,
                controls_closed: false,
                events,
                decoder: AudioDecoder::default(),
                pending_asr: HashSet::new(),
                buffered_bytes: 0,
                commit_pending: false,
                awaiting_commit: false,
                committed_turn: false,
                waiting_for_interruption: false,
                interrupt: None,
                context_replacement: None,
                replacement_commands: VecDeque::new(),
                preempting_response: None,
                preempt_frame_pending: None,
                active_response,
                spoken: VecDeque::new(),
                spoken_items: Vec::new(),
                spoken_pending: false,
                notice: None,
                abandoned_notices: VecDeque::new(),
                notice_cleanup: VecDeque::new(),
                notice_delete_events: VecDeque::new(),
                input_speech: false,
                input_speech_item_id: None,
                awaiting_speech_response: false,
                context_refresh_pending: false,
                context_response_pending: VecDeque::new(),
                user_texts: VecDeque::new(),
                prepared_text: None,
                text_turn: None,
                text_correlation: sender.text_correlation.clone(),
                text_correlations: sender.text_correlations.clone(),
                received_text_sequence: 0,
                speech_sequence: 0,
                response_sequence: 0,
                text_cancelled_response: None,
                text_cancel_rejected_response: None,
                interrupt_for_text: false,
                retired_text_creates: VecDeque::new(),
                context_generation_waiting: None,
                context_generations: VecDeque::new(),
                finished: false,
            },
            sender,
            media_events,
        )
    }

    pub(super) fn bind_diagnostics(&mut self, diagnostics: super::diagnostics::Diagnostics) {
        self.diagnostics = Some(diagnostics);
    }
    pub(super) fn event_sender(&self) -> MediaEventsSender {
        self.events.clone()
    }

    pub(super) fn subscribe_active_response(&self) -> watch::Receiver<Option<String>> {
        self.active_response.subscribe()
    }

    pub(super) fn begin_context_frame(
        &mut self,
        tool_feedback: bool,
    ) -> (bool, Option<TextRequest>) {
        // Only refreshes already consumed by this socket owner are covered by
        // the Frame about to be installed. New requests remain in the input
        // queue, so an ACK cannot erase a later Signal update.
        let refresh = std::mem::take(&mut self.context_refresh_pending);
        // A provider response with tool calls ends before the user's turn has
        // finished. Leave the cue queued while that turn still owns the next
        // generation, so its tool output and the cue cannot share a reply.
        // A replacement only owns the cancelled reply's slot. If tool feedback
        // already owns that slot, discard just the replacement instead of
        // replaying it after another response has run.
        if tool_feedback {
            if let Some(origin) = self
                .context_response_pending
                .front()
                .and_then(|request| request.replacement.as_ref())
            {
                self.observe_replacement_skipped(&origin.response_id, "tool_continuation");
                self.context_response_pending.pop_front();
            }
        }
        let cue = if !tool_feedback
            && !self.has_pending_user_text()
            && self.text_turn.is_none()
            && self.controls.is_empty()
            && self.context_response_available()
        {
            self.take_context_request()
        } else {
            None
        };
        self.context_refresh_pending =
            !self.context_response_pending.is_empty() || !self.user_texts.is_empty();
        (refresh, cue)
    }

    fn take_context_request(&mut self) -> Option<TextRequest> {
        let mut first = self.context_response_pending.pop_front()?;
        let Some(render_batch) = first.merge_renderer.take() else {
            return Some(first);
        };
        let mut members = vec![first];
        let mut rendered = None;
        while let Some(next) = self.context_response_pending.front() {
            // Each application renderer defines one compatible batch. The
            // socket owner freezes only adjacent opted-in requests already
            // pending at this idle boundary. A different/default request keeps
            // its FIFO position, and later arrivals retain their own response.
            if !next
                .merge_renderer
                .is_some_and(|renderer| std::ptr::fn_addr_eq(renderer, render_batch))
            {
                break;
            }
            let texts: Vec<&str> = members
                .iter()
                .map(|request| request.text.as_str())
                .chain(std::iter::once(next.text.as_str()))
                .collect();
            let candidate = render_batch(&texts);
            // A combined cue shares the original text budget. Keep an excess
            // or unusable rendering out of this batch so those original cues
            // remain queued intact instead of being rejected or truncated.
            if candidate.trim().is_empty() || candidate.len() > MAX_TEXT_BYTES {
                break;
            }
            members.push(
                self.context_response_pending
                    .pop_front()
                    .expect("pending batch member"),
            );
            rendered = Some(candidate);
        }
        Some(match rendered {
            Some(text) => TextRequest::merged(text, members),
            None => members.pop().expect("original context request"),
        })
    }

    pub(super) fn prepare_text_frame(&mut self) {
        // The socket reader maintains voice activity. Select a queued user only
        // after the preceding response has ended, so its old callbacks cannot
        // acquire the new input's owner during the next Frame preparation.
        if self.prepared_text.is_none()
            && !self.user_texts.is_empty()
            && self.context_response_available()
        {
            if let Some(previous) = self.text_turn.take() {
                if !previous.last_response_id.is_empty() && previous.terminal.is_none() {
                    self.publish_text_request_event(&previous.request, json!({
                        "type": if previous.request.user { "agentview.text_response_completed" } else { "agentview.context_response_completed" },
                        "item_id": previous.request.item_id,
                        "response_id": previous.last_response_id,
                        "status": "cancelled",
                    }));
                }
                previous.request.finish(QwenRealtimeTextReply {
                    response_id: previous.last_response_id,
                    text: previous.text,
                    status: QwenRealtimeResponseStatus::Cancelled,
                    error: None,
                });
            }
            self.prepared_text = self.user_texts.pop_front();
            self.interrupt_for_text = false;
            self.text_correlation.send_replace(
                self.prepared_text
                    .as_ref()
                    .and_then(|text| text.correlation.clone()),
            );
        }
    }

    pub(super) fn take_prepared_text(&mut self) -> Option<TextRequest> {
        self.prepared_text.take()
    }

    pub(super) fn has_pending_user_text(&self) -> bool {
        // The application can accept a user input while the socket owner awaits
        // a context ACK. Give that input the next reply even before the owner
        // receives it, so it does not have to cancel a freshly started cue.
        !self.user_texts.is_empty()
            || self.prepared_text.is_some()
            || self.received_text_sequence != self.text_correlations.accepted_text_sequence()
    }

    pub(super) fn defer_text(&mut self, text: TextRequest) {
        if text.user {
            self.user_texts.push_front(text);
        } else {
            self.context_response_pending.push_front(text);
        }
        self.context_refresh_pending = true;
    }

    pub(super) fn begin_text_response(&mut self, request: TextRequest, event_id: String) {
        self.text_turn = Some(ActiveTextTurn {
            request,
            response_id: None,
            last_response_id: String::new(),
            response_event_id: event_id,
            speech_sequence: self.speech_sequence,
            continuation: false,
            text: String::new(),
            terminal: None,
        });
    }

    pub(super) fn fail_text(&self, request: TextRequest, reason: &'static str, fault: Fault) {
        if !request.user {
            self.publish_text_request_event(
                &request,
                json!({"type":"agentview.context_response_failed",
                "reason":reason}),
            );
        }
        self.text_correlation.send_replace(None);
        request.reject(fault);
    }

    pub(super) fn retain_context_response(&mut self, request: TextRequest) {
        // Replacement cues belong to the interrupted response and the user turn
        // observed at admission. Once another turn or newer provider response
        // owns this Frame, discard only that cue instead of replaying the old
        // replacement after another reply.
        if let Some(origin) = &request.replacement {
            let user_intervened = origin.speech_sequence != self.speech_sequence
                || origin.text_sequence != self.text_correlations.accepted_text_sequence()
                || !self.user_texts.is_empty()
                || self.prepared_text.is_some();
            let reason = if !user_intervened && origin.response_sequence != self.response_sequence {
                "response_superseded"
            } else {
                "user_turn"
            };
            self.observe_replacement_skipped(&origin.response_id, reason);
            return;
        }
        // Correlated completion commands represent one queued delivery. Voice
        // may win this Frame, but must not consume that unstarted delivery.
        // Legacy uncorrelated optional cues retain their documented skip policy.
        if request.sources().any(|source| source.correlation.is_some()) {
            self.defer_text(request);
        }
    }

    pub(super) fn replacement_is_superseded(&self, request: &TextRequest) -> bool {
        // The socket reader counts voice turns and provider responses, while the
        // Component control queue counts accepted text before that text reaches
        // this reader. All advance independently of Frame ACKs. An old
        // replacement yields even if a voice turn or intervening response already
        // ended or new text still waits in either queue. Only its optional
        // generation is discarded; current input continues.
        request.replacement.as_ref().is_some_and(|origin| {
            origin.speech_sequence != self.speech_sequence
                || origin.text_sequence != self.text_correlations.accepted_text_sequence()
                || origin.response_sequence != self.response_sequence
                || !self.user_texts.is_empty()
                || self.prepared_text.is_some()
        })
    }

    fn observe_replacement_skipped(&self, response_id: &str, reason: &str) {
        self.publish_context_refresh_event(json!({
            "type":"agentview.context_replacement_skipped",
            "response_id":response_id, "reason":reason,
        }));
    }

    fn active_unpreempted_response(&self) -> bool {
        self.decoder
            .active_response()
            .is_some_and(|active| self.preempting_response.as_deref() != Some(active))
    }

    pub(super) fn clear_preempting_response(&mut self) {
        self.preempting_response = None;
        self.preempt_frame_pending = None;
    }

    fn turn_uninterrupted(
        &self,
        speech_sequence: u64,
        text_sequence: u64,
        response_sequence: u64,
    ) -> bool {
        speech_sequence == self.speech_sequence
            && text_sequence == self.text_correlations.accepted_text_sequence()
            && self.received_text_sequence == self.text_correlations.accepted_text_sequence()
            && response_sequence == self.response_sequence
            && !self.input_speech
            && !self.awaiting_speech_response
            && !self.awaiting_commit
            && self.user_texts.is_empty()
            && self.prepared_text.is_none()
            && !self.interrupt_for_text
    }

    fn begin_direct_replacement_preemption(
        &mut self,
        response_id: String,
        mut instruction: TextRequest,
        origin: ContextReplacementOrigin,
    ) {
        self.publish_context_refresh_event(json!({
            "type": "agentview.context_replacement_preempting",
            "response_id": response_id,
            "cancel_rejected": true,
        }));
        instruction.replacement = Some(origin);
        self.context_refresh_pending = true;
        self.context_response_pending.push_front(instruction);
        self.preempting_response = Some(response_id.clone());
        self.preempt_frame_pending = Some(response_id);
    }

    fn try_begin_direct_text_preemption(&mut self) {
        // Why check: On `smart_turn_v2` voice auto-replies, Qwen rejects
        // `response.cancel` while keeping the old reply open for 6-13s.
        // `text_cancel_rejected_response` records that rejection for the active
        // response; however, if microphone speech is currently mid-utterance,
        // Qwen's VAD owns the turn until it commits or ends with `turn_invalid`.
        // Without checking both the active response and speech state, formal
        // text would either stall 10s behind an uncancellable auto-reply or
        // fire `response.create` inside live user speech. Enter direct
        // preemption only while the same response is active, user text is still
        // queued, and no microphone utterance owns the floor.
        let Some(active_id) = self.decoder.active_response().map(str::to_owned) else {
            self.text_cancel_rejected_response = None;
            return;
        };
        if self.text_cancel_rejected_response.as_deref() != Some(active_id.as_str()) {
            return;
        }
        if self.user_texts.is_empty() && self.prepared_text.is_none() {
            self.text_cancel_rejected_response = None;
            return;
        }
        if !self.input_speech
            && !self.awaiting_speech_response
            && !self.awaiting_commit
            && self.preempting_response.as_deref() != Some(active_id.as_str())
        {
            self.text_cancel_rejected_response = None;
            self.text_cancelled_response = None;
            self.interrupt_for_text = false;
            self.publish_context_refresh_event(json!({
                "type": "agentview.text_response_preempting",
                "response_id": active_id,
            }));
            self.context_refresh_pending = true;
            self.preempting_response = Some(active_id.clone());
            self.preempt_frame_pending = Some(active_id);
        }
    }

    fn replacement_admission_rejection(
        &self,
        response_id: &str,
        text_sequence: u64,
    ) -> Option<&'static str> {
        // The application captured a response ID before this control reached the
        // socket owner. A response may end, or voice/text may take the next turn,
        // across that handoff. Reject only this optional request so an old cue
        // cannot cancel a newer response or replace the user's pending reply.
        // Accepted/received text counts also expose formal input that still waits
        // in either control queue before this socket owner can receive it.
        if self.decoder.active_response() != Some(response_id) {
            Some("stale_response")
        } else if self.input_speech
            || self.awaiting_speech_response
            || self.awaiting_commit
            || !self.user_texts.is_empty()
            || self.prepared_text.is_some()
            || self.interrupt_for_text
            || text_sequence != self.text_correlations.accepted_text_sequence()
            || self.received_text_sequence != self.text_correlations.accepted_text_sequence()
        {
            Some("user_turn")
        } else if self.interrupt.is_some()
            || self.context_replacement.is_some()
            || self.text_cancelled_response.is_some()
            || self.text_cancel_rejected_response.is_some()
            || self.preempting_response.is_some()
        {
            Some("cancellation_pending")
        } else {
            None
        }
    }

    async fn send_replacement_cancel(
        &mut self,
        socket: &mut Socket,
        response_id: String,
        text_sequence: u64,
        instruction: TextRequest,
    ) -> Result<(), Error> {
        static NEXT_REPLACEMENT_CANCEL: AtomicU64 = AtomicU64::new(1);
        let cancel_event_id = format!(
            "{REPLACEMENT_CANCEL_PREFIX}{}",
            NEXT_REPLACEMENT_CANCEL.fetch_add(1, Ordering::Relaxed)
        );
        transport::send(
            socket,
            json!({"type":"response.cancel", "event_id":cancel_event_id}).to_string(),
        )
        .await?;
        self.publish_context_refresh_event(json!({
            "type":"agentview.context_replacement_cancel_sent",
            "response_id":response_id, "event_id":cancel_event_id,
        }));
        self.context_replacement = Some(PendingContextReplacement {
            response_id,
            cancel_event_id,
            instruction,
            speech_sequence: self.speech_sequence,
            text_sequence,
            response_sequence: self.response_sequence,
        });
        Ok(())
    }

    async fn replace_context_response(
        &mut self,
        socket: &mut Socket,
        request: ReplaceContextResponse,
    ) -> Result<(), Error> {
        if let Some(reason) =
            self.replacement_admission_rejection(&request.response_id, request.text_sequence)
        {
            self.observe_replacement_skipped(&request.response_id, reason);
            return Ok(());
        }
        self.send_replacement_cancel(
            socket,
            request.response_id,
            request.text_sequence,
            request.instruction,
        )
        .await
    }

    pub(super) fn settle_text_turn(&mut self) {
        if self
            .text_turn
            .as_ref()
            .is_some_and(|turn| turn.terminal.is_some())
        {
            let mut turn = self.text_turn.take().expect("settled text response");
            let reply = turn.terminal.take().expect("terminal text reply");
            self.publish_text_request_event(&turn.request, json!({
                "type":if turn.request.user { "agentview.text_response_completed" } else { "agentview.context_response_completed" },
                "item_id":turn.request.item_id,
                "response_id":reply.response_id, "status":response_status(reply.status),
            }));
            turn.request.finish(reply);
            self.text_correlation.send_replace(None);
        }
    }

    pub(super) fn settle_context_only_tool_turn(&mut self) {
        // The native response already finished, and its real tool receipts
        // have now been acknowledged. A correlated text caller otherwise waits
        // forever for the continuation deliberately omitted by this policy.
        // Resolve only that waiting completed-tool turn, retaining its actual
        // response ID/text; no synthetic audio or model output is produced.
        if let Some(turn) = self.text_turn.as_mut().filter(|turn| {
            turn.continuation && turn.response_id.is_none() && turn.terminal.is_none()
        }) {
            turn.continuation = false;
            turn.terminal = Some(QwenRealtimeTextReply {
                response_id: turn.last_response_id.clone(),
                text: turn.text.clone(),
                status: QwenRealtimeResponseStatus::Completed,
                error: None,
            });
        }
        self.settle_text_turn();
    }

    fn observe_text_turn(&mut self, event: &Value) {
        let Some(mut turn) = self.text_turn.take() else {
            return;
        };
        match event["type"].as_str() {
            Some("response.created") if turn.response_id.is_none() => {
                // Qwen's response.created does not echo the client's create ID.
                // If VAD advanced after our create, it may describe automatic
                // speech rather than this text. Preserve the original request
                // and its ACKed item until that voice response ends; assigning
                // this ambiguous response would send a voice answer to text.
                if turn.speech_sequence != self.speech_sequence {
                    self.defer_unbound_text(turn);
                    return;
                }
                if let Some(response_id) = event["response"]["id"].as_str() {
                    turn.response_id = Some(response_id.to_owned());
                    turn.last_response_id = response_id.to_owned();
                    turn.continuation = false;
                    turn.text.clear();
                    let correlations = turn.request.correlations();
                    // The acknowledged request owns the whole origin set.
                    // Bind it to this actual provider response, keeping a
                    // merged event's tools away from a borrowed first origin.
                    if !correlations.is_empty() {
                        self.text_correlations
                            .remember_response(response_id, &correlations);
                    }
                    turn.request.admit(response_id);
                    self.publish_text_request_event(&turn.request, json!({
                        "type":if turn.request.user { "agentview.text_response_started" } else { "agentview.context_response_started" },
                        "item_id":turn.request.item_id,
                        "response_id":response_id,
                    }));
                }
            }
            Some("response.audio_transcript.done" | "response.text.done")
                if event["response_id"].as_str() == turn.response_id.as_deref() =>
            {
                if let Some(text) = event["transcript"]
                    .as_str()
                    .or_else(|| event["text"].as_str())
                {
                    turn.text = text.to_owned();
                }
            }
            Some("response.done")
                if event["response"]["id"].as_str() == turn.response_id.as_deref() =>
            {
                let response = &event["response"];
                // The terminal envelope also carries the provider's final
                // content. Some sessions omit separate transcript/text-done
                // events; keep their actual text in the acknowledged receipt.
                if turn.text.is_empty() {
                    turn.text = response["output"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|item| item["type"] == "message" && item["role"] == "assistant")
                        .flat_map(|item| item["content"].as_array().into_iter().flatten())
                        .filter_map(|part| {
                            part["transcript"]
                                .as_str()
                                .or_else(|| part["text"].as_str())
                        })
                        .collect();
                }
                let output = response["output"].as_array();
                let tools = output
                    .into_iter()
                    .flatten()
                    .filter(|item| item["type"] == "function_call");
                let mut has_tools = false;
                let correlations = turn.request.correlations();
                for tool in tools {
                    has_tools = true;
                    if let Some(call_id) = tool["call_id"].as_str() {
                        self.text_correlations.remember(call_id, &correlations);
                    }
                }
                let status = match response["status"].as_str() {
                    Some("completed") => QwenRealtimeResponseStatus::Completed,
                    Some("cancelled") => QwenRealtimeResponseStatus::Cancelled,
                    Some("incomplete") => QwenRealtimeResponseStatus::Incomplete,
                    _ => QwenRealtimeResponseStatus::Failed,
                };
                if status == QwenRealtimeResponseStatus::Completed && has_tools {
                    turn.continuation = true;
                    turn.response_id = None;
                } else {
                    turn.terminal = Some(QwenRealtimeTextReply {
                        response_id: turn.response_id.clone().unwrap_or_default(),
                        text: turn.text.clone(),
                        status,
                        error: (status == QwenRealtimeResponseStatus::Failed).then(|| {
                            super::output::server_error(&response["status_details"]["error"])
                        }),
                    });
                }
            }
            _ => {}
        }
        self.text_turn = Some(turn);
    }

    // Voice VAD and an explicit create can advance before the create has a
    // provable response identity. Preserve the original ACKed text, clearing
    // only this create's ownership; the voice terminal opens the next Frame.
    fn defer_unbound_text(&mut self, turn: ActiveTextTurn) {
        self.publish_text_request_event(
            &turn.request,
            json!({
                "type":"agentview.text_response_deferred",
                "item_id":turn.request.item_id, "reason":"user_turn",
            }),
        );
        self.text_correlation.send_replace(None);
        if turn.request.user {
            self.context_generation_waiting = None;
            if self.retired_text_creates.len() == ABANDONED_NOTICES {
                self.retired_text_creates.pop_front();
            }
            self.retired_text_creates.push_back(turn.response_event_id);
            self.defer_text(turn.request);
        } else {
            // Qwen can open the user's automatic response before rejecting our
            // optional create. Keep ownership of that possible refusal until
            // the response ends, including errors that name only response.create.
            // The refusal then cleans up the cue without failing user speech.
            self.retain_context_response(turn.request);
        }
    }

    pub(super) fn isolated_text_failure(&self, event: &Value) -> bool {
        event["type"] == "response.done"
            && self.text_turn.as_ref().is_some_and(|turn| {
                turn.response_id.as_deref() == event["response"]["id"].as_str()
                    && turn.terminal.as_ref().is_some_and(|reply| {
                        matches!(
                            reply.status,
                            QwenRealtimeResponseStatus::Failed
                                | QwenRealtimeResponseStatus::Incomplete
                        )
                    })
            })
    }

    pub(super) fn context_response_available(&self) -> bool {
        !self.active_unpreempted_response()
            && !self.input_speech
            && !self.awaiting_speech_response
            && !self.awaiting_commit
            && !self.spoken_pending
            && !self.waiting_for_interruption
            && self.context_generation_waiting.is_none()
    }

    pub(super) fn expect_context_response(
        &mut self,
        event_id: String,
        provider_session_id: String,
        revision: FrameRevision,
        cue_item: Option<String>,
    ) {
        self.context_generation_waiting = Some(event_id.clone());
        if self.context_generations.len() == ABANDONED_NOTICES {
            self.context_generations.pop_front();
        }
        self.context_generations.push_back(ContextResponseRequest {
            event_id,
            provider_session_id,
            revision,
            cue_item,
        });
    }

    pub(super) fn owns_context_cue(&self, item_id: &str) -> bool {
        self.context_generations
            .iter()
            .any(|request| request.cue_item.as_deref() == Some(item_id))
    }

    fn context_response_rejection(&self, event: &Value) -> Option<(ContextResponseRequest, bool)> {
        if event["type"] != "error" || event["error"]["type"] != "invalid_request_error" {
            return None;
        }
        let explicit = event["error"]["event_id"].as_str();
        let request = self.context_generations.iter().find(|request| {
            explicit == Some(request.event_id.as_str())
                || (explicit.is_none()
                    && event["error"]["param"] == "response.create"
                    && self.context_generation_waiting.as_deref()
                        == Some(request.event_id.as_str()))
        })?;
        Some((
            request.clone(),
            self.context_generation_waiting.as_deref() == Some(request.event_id.as_str()),
        ))
    }

    pub(super) fn observe_context_rejection(&self, event: Value) {
        // The context writer classified this optional request refusal before
        // the audio decoder. Publish its diagnostic without failing playback.
        self.events.publish_server_event(Arc::new(event));
    }

    pub(super) fn publish_context_refresh_event(&self, event: Value) {
        // Local delivery observations share the raw media stream so the owning
        // application can record ACK outcomes even when SDK tracing is filtered.
        // The context writer supplies only IDs, counters and fixed status text.
        self.events.publish_server_event(Arc::new(event));
    }

    fn publish_text_request_event(&self, request: &TextRequest, event: Value) {
        for source in request.sources() {
            let mut observed = event.clone();
            observed["correlation"] = json!(source.correlation);
            self.publish_context_refresh_event(observed);
        }
    }

    pub(super) fn owns_control_error(&self, event: &Value) -> bool {
        self.rejected_notice(event).is_some()
            || self.is_cancel_rejection(event)
            || self.context_response_rejection(event).is_some()
            || self.text_response_rejection(event)
            || self.retired_text_rejection(event)
    }

    fn retired_text_rejection(&self, event: &Value) -> bool {
        // A deferred create and the next create advance independently of late
        // provider error delivery. Ignore only a refusal with an exact retired
        // client event ID, so it cannot reject the newer request or voice.
        event["type"] == "error"
            && event["error"]["type"] == "invalid_request_error"
            && event["error"]["event_id"].as_str().is_some_and(|id| {
                self.retired_text_creates
                    .iter()
                    .any(|retired| retired == id)
            })
    }

    fn text_response_rejection(&self, event: &Value) -> bool {
        // The local explicit create owns one pending response. A rejection of
        // this event must fail only that input, while unrelated transport or
        // provider errors keep their existing failure behavior.
        event["type"] == "error"
            && event["error"]["type"] == "invalid_request_error"
            && self.text_turn.as_ref().is_some_and(|turn| {
                turn.request.user
                    && turn.response_id.is_none()
                    && !turn.continuation
                    && (event["error"]["event_id"].as_str()
                        == Some(turn.response_event_id.as_str())
                        || (event["error"]["event_id"].is_null()
                            && event["error"]["param"] == "response.create"))
            })
    }

    pub(super) fn observe(&mut self, event: &Value) -> Result<bool, Error> {
        if let Some(d) = &self.diagnostics {
            d.received(event);
        }
        if self.events.raw.receiver_count() > 0 {
            self.events.publish_server_event(Arc::new(event.clone()));
        }
        if self.is_cancel_rejection(event) {
            // Why check: Qwen `smart_turn_v2` rejects `response.cancel` on
            // voice-auto-triggered replies with `Conversation has no active
            // response.` while continuing to stream the old reply for 6-13s.
            // Correlating the rejection to the pending replacement, explicit
            // interrupt, or formal text cancel lets `replace_context_response`
            // and `submit_text` fall back immediately to direct `item.create` +
            // `response.create` preemption while the target response still owns
            // the floor without intervening user speech/text. If user input
            // intervened during the cancel RTT, skip only the replacement so
            // the user turn keeps ownership.
            let reference = event["error"]["event_id"]
                .as_str()
                .or_else(|| event["error"]["request_event_id"].as_str());
            let matched_replacement = self.context_replacement.as_ref().is_some_and(|pending| {
                reference.is_none() || reference == Some(pending.cancel_event_id.as_str())
            });
            if matched_replacement {
                if let Some(pending) = self.context_replacement.take() {
                    if self.decoder.active_response() != Some(pending.response_id.as_str()) {
                        self.observe_replacement_skipped(&pending.response_id, "stale_response");
                    } else if self.turn_uninterrupted(
                        pending.speech_sequence,
                        pending.text_sequence,
                        pending.response_sequence,
                    ) {
                        let origin = ContextReplacementOrigin {
                            response_id: pending.response_id.clone(),
                            speech_sequence: pending.speech_sequence,
                            text_sequence: pending.text_sequence,
                            response_sequence: pending.response_sequence,
                        };
                        self.begin_direct_replacement_preemption(
                            pending.response_id,
                            pending.instruction,
                            origin,
                        );
                    } else {
                        self.observe_replacement_skipped(&pending.response_id, "user_turn");
                    }
                }
            } else if !reference.is_some_and(|id| id.starts_with(REPLACEMENT_CANCEL_PREFIX)) {
                if let Some(request) = self.interrupt.take() {
                    let _ = request
                        .result
                        .send(Err(super::output::server_error(&event["error"])));
                } else if let Some(cancelled_id) = self.text_cancelled_response.take() {
                    if self.decoder.active_response() == Some(cancelled_id.as_str()) {
                        self.text_cancel_rejected_response = Some(cancelled_id);
                        self.try_begin_direct_text_preemption();
                    }
                }
            }
            return Ok(true);
        }

        let decoded = self.decoder.decode(event)?;
        // Why check: `AudioDecoder` classifies trailing deltas or a delayed
        // `response.done` for an already preempted/retired response as
        // `StaleResponse`. Consuming them before mutating `Media` prevents a
        // late old `response.done` from wiping the new response's `notice`,
        // `text_turn`, `context_generation_waiting`, or diagnostics owner.
        // Observe-only and report `Ok(false)` so `admit` drops the stale event.
        if let AudioDecodeOutcome::StaleResponse {
            response_id,
            event_type,
        } = decoded
        {
            tracing::warn!(
                event = "qwen_stale_response_event_ignored",
                stale_response_id = %response_id,
                event_type = %event_type,
                active_response_id = self.decoder.active_response(),
                "ignoring residual event for retired response"
            );
            self.publish_context_refresh_event(json!({
                "type": "agentview.stale_response_event_ignored",
                "response_id": response_id,
                "event_type": event_type,
                "active_response_id": self.decoder.active_response(),
            }));
            return Ok(false);
        }

        if let AudioDecodeOutcome::Preempted {
            preempted_response_id,
            started_response_id,
        } = decoded
        {
            tracing::warn!(
                event = "qwen_response_preempted",
                preempted_response_id = %preempted_response_id,
                response_id = %started_response_id,
                "new response.created preempted active response without response.done"
            );
            self.publish_context_refresh_event(json!({
                "type": "agentview.response_preempted",
                "preempted_response_id": preempted_response_id,
                "response_id": started_response_id,
            }));
            self.settle_preempted_response(&preempted_response_id);
            if let Some(notice) = self.notice.as_ref().filter(|notice| notice.requested) {
                tracing::info!(
                    event = "qwen_spoken_notice_response",
                    item_id = notice.item_id,
                    response_id = started_response_id.as_str()
                );
            }
            self.observe_text_turn(event);
            if self.mode == Mode::SmartTurnV2 {
                self.awaiting_commit = false;
                self.awaiting_speech_response = false;
                self.response_sequence = self.response_sequence.wrapping_add(1);
                self.active_response
                    .send_replace(Some(started_response_id.clone()));
            }
            self.events
                .publish(QwenRealtimeAudioEvent::ResponseStarted {
                    response_id: started_response_id,
                });
            if let Some(d) = &self.diagnostics {
                d.admitted(event);
            }
            return Ok(true);
        }

        match event["type"].as_str() {
            Some("input_audio_buffer.speech_started") => {
                self.speech_sequence = self.speech_sequence.wrapping_add(1);
                self.text_correlation.send_replace(None);
                self.input_speech = true;
                self.input_speech_item_id = event["item_id"].as_str().map(str::to_owned);
                self.awaiting_speech_response = true;
                // User speech can win the race with optional text insertion.
                // Do not request a second response inside that user's turn.
                if self.notice.as_ref().is_some_and(|notice| !notice.requested) {
                    self.abandon_notice("user_speech", true);
                }
            }
            Some("input_audio_buffer.speech_stopped") => {
                self.input_speech = false;
                self.input_speech_item_id = None;
                if event["reason"] == "turn_invalid" {
                    self.awaiting_speech_response = false;
                    self.try_begin_direct_text_preemption();
                }
            }
            Some("conversation.item.created") => {
                let item_id = event["item"]["id"].as_str();
                if let Some(notice) = self
                    .notice
                    .as_mut()
                    .filter(|notice| Some(notice.item_id.as_str()) == item_id && !notice.created)
                {
                    notice.created = true;
                    self.spoken_items.push(notice.item_id.clone());
                    tracing::info!(event = "qwen_spoken_notice_ack", item_id = notice.item_id);
                } else if let Some(index) = self
                    .abandoned_notices
                    .iter()
                    .position(|notice| Some(notice.item_id.as_str()) == item_id)
                {
                    // A late ACK proves the abandoned optional item exists.
                    // Retire it through optional cleanup, without generating
                    // or retrying the discarded notification.
                    let notice = self
                        .abandoned_notices
                        .remove(index)
                        .expect("matched notice");
                    self.queue_notice_cleanup(notice.item_id);
                }
            }
            Some("conversation.item.deleted") => {
                self.notice_delete_events
                    .retain(|(_, item_id)| Some(item_id.as_str()) != event["item_id"].as_str());
            }
            Some("response.created") => {
                if let Some(notice) = self.notice.as_ref().filter(|notice| notice.requested) {
                    tracing::info!(
                        event = "qwen_spoken_notice_response",
                        item_id = notice.item_id,
                        response_id = event["response"]["id"].as_str()
                    );
                }
            }
            Some("response.done") => {
                let was_preempting = event["response"]["id"]
                    .as_str()
                    .is_some_and(|id| self.preempting_response.as_deref() == Some(id));
                if was_preempting {
                    self.clear_preempting_response();
                }
                self.text_cancelled_response = None;
                self.text_cancel_rejected_response = None;
                if !was_preempting {
                    self.context_generation_waiting = None;
                }
                self.spoken_pending = false;
                self.notice = None;
            }
            _ => {}
        }
        self.observe_text_turn(event);
        if self.mode == Mode::SmartTurnV2 {
            match event["type"].as_str() {
                Some("input_audio_buffer.speech_started") if self.decoder.is_responding() => {
                    // Qwen owns interruption. Once it detects the new speech,
                    // wait for the former response's done before forwarding
                    // more audio that could trigger a reply on the old Frame.
                    self.waiting_for_interruption = true;
                }
                Some("response.done" | "input_audio_buffer.speech_stopped") => {
                    self.waiting_for_interruption = false;
                }
                _ => {}
            }
        }
        if let AudioDecodeOutcome::Event(event) = decoded {
            match &event {
                QwenRealtimeAudioEvent::InputCommitted { item_id } => {
                    if self.mode == Mode::SmartTurnV2 {
                        // Qwen can commit an utterance without sending speech_stopped.
                        // Release its speech gate so queued interactions can run after
                        // the automatic reply. A commit for an earlier item leaves
                        // newer microphone speech in control of the next turn.
                        if self.input_speech_item_id.as_deref() == Some(item_id.as_str()) {
                            self.input_speech = false;
                            self.input_speech_item_id = None;
                        }
                        // The server owns utterance commitment. Bound optional
                        // transcript drain state without rejecting a server turn.
                        if self.pending_asr.len() < MAX_PENDING_TRANSCRIPTIONS {
                            self.pending_asr.insert(item_id.clone());
                        }
                        self.awaiting_commit = true;
                        self.events.publish(event);
                        return Ok(true);
                    }
                    if self.pending_asr.len() >= MAX_PENDING_TRANSCRIPTIONS {
                        return Err(Error::Limit {
                            name: "pending_transcriptions",
                            limit: MAX_PENDING_TRANSCRIPTIONS,
                            observed: self.pending_asr.len(),
                            fault: Fault::retryable(Code::Limit, Reason::OutputLimit),
                        });
                    }
                    if !self.awaiting_commit || !self.pending_asr.insert(item_id.clone()) {
                        return Err(transport::protocol_fault());
                    }
                    self.awaiting_commit = false;
                    self.awaiting_speech_response = false;
                    self.committed_turn = true;
                }
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if self.mode == Mode::SmartTurnV2 =>
                {
                    self.awaiting_commit = false;
                    self.awaiting_speech_response = false;
                    self.response_sequence = self.response_sequence.wrapping_add(1);
                    self.active_response.send_replace(Some(response_id.clone()));
                }
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    ..
                } => {
                    self.active_response.send_replace(None);
                    // This pending replacement is owned by the response the socket
                    // reader cancelled. Wait for its actual cancelled terminal
                    // before arming the replacement cue; intervening speech/text
                    // discards only this optional cue.
                    if let Some(mut pending) = self
                        .context_replacement
                        .take_if(|pending| pending.response_id == *response_id)
                    {
                        let turn_uninterrupted = self.turn_uninterrupted(
                            pending.speech_sequence,
                            pending.text_sequence,
                            pending.response_sequence,
                        );
                        if *status == QwenRealtimeResponseStatus::Cancelled && turn_uninterrupted {
                            pending.instruction.replacement = Some(ContextReplacementOrigin {
                                response_id: pending.response_id,
                                speech_sequence: pending.speech_sequence,
                                text_sequence: pending.text_sequence,
                                response_sequence: pending.response_sequence,
                            });
                            self.context_refresh_pending = true;
                            self.context_response_pending
                                .push_front(pending.instruction);
                        } else {
                            self.observe_replacement_skipped(
                                &pending.response_id,
                                if *status == QwenRealtimeResponseStatus::Cancelled {
                                    "user_turn"
                                } else {
                                    "response_not_cancelled"
                                },
                            );
                        }
                    }
                    if self
                        .interrupt
                        .as_ref()
                        .is_some_and(|request| request.response_id == *response_id)
                    {
                        if let Some(request) = self.interrupt.take() {
                            let _ = request
                                .result
                                .send(Ok(*status == QwenRealtimeResponseStatus::Cancelled));
                        }
                    }
                }
                QwenRealtimeAudioEvent::InputTranscriptDone { item_id, .. }
                | QwenRealtimeAudioEvent::InputTranscriptFailed { item_id, .. } => {
                    self.pending_asr.remove(item_id);
                }
                _ => {}
            }
            self.events.publish(event);
        }
        if let Some(d) = &self.diagnostics {
            d.admitted(event);
        }
        Ok(true)
    }

    fn settle_preempted_response(&mut self, preempted_id: &str) {
        if self.text_cancelled_response.as_deref() == Some(preempted_id) {
            self.text_cancelled_response = None;
        }
        if self.text_cancel_rejected_response.as_deref() == Some(preempted_id) {
            self.text_cancel_rejected_response = None;
        }
        if self.preempting_response.as_deref() == Some(preempted_id) {
            self.preempting_response = None;
        }
        if self.preempt_frame_pending.as_deref() == Some(preempted_id) {
            self.preempt_frame_pending = None;
        }
        self.waiting_for_interruption = false;
        self.spoken_pending = false;
        self.notice = None;
        // Why check: `self.text_turn` may either own the preempted `resp1`
        // (`response_id == Some(preempted_id)`) or already represent the newly
        // submitted preempting `resp2` (`response_id == None`). Cancel only a
        // turn bound to `preempted_id` so `resp2`'s waiting `ActiveTextTurn`
        // remains intact to bind `started_response_id`.
        if self
            .text_turn
            .as_ref()
            .is_some_and(|turn| turn.response_id.as_deref() == Some(preempted_id))
        {
            if let Some(turn) = self.text_turn.as_mut() {
                turn.terminal = Some(QwenRealtimeTextReply {
                    response_id: preempted_id.to_owned(),
                    text: turn.text.clone(),
                    status: QwenRealtimeResponseStatus::Cancelled,
                    error: None,
                });
            }
            self.settle_text_turn();
        }
        if let Some(pending) = self
            .context_replacement
            .take_if(|pending| pending.response_id == preempted_id)
        {
            let user_intervened = !self.turn_uninterrupted(
                pending.speech_sequence,
                pending.text_sequence,
                pending.response_sequence,
            );
            self.observe_replacement_skipped(
                &pending.response_id,
                if user_intervened {
                    "user_turn"
                } else {
                    "response_superseded"
                },
            );
        }
        if self
            .interrupt
            .as_ref()
            .is_some_and(|request| request.response_id == preempted_id)
        {
            if let Some(request) = self.interrupt.take() {
                let _ = request.result.send(Ok(true));
            }
        }
        self.active_response.send_replace(None);
        self.events.publish(QwenRealtimeAudioEvent::ResponseEnded {
            response_id: preempted_id.to_owned(),
            status: QwenRealtimeResponseStatus::Cancelled,
            error: None,
        });
    }

    /// Waits for the next committed user utterance or the end of input.
    pub(super) async fn wait_for_turn(&mut self, socket: &mut Socket) -> Result<bool, Error> {
        if self.commit_pending {
            self.commit(socket).await?;
        }
        loop {
            if self.committed_turn {
                return Ok(true);
            }
            if self.finished {
                self.drain_transcripts(socket).await?;
                return Ok(false);
            }
            let (event, _) = self.receive(socket, false).await?;
            let kind = event["type"]
                .as_str()
                .ok_or_else(transport::protocol_fault)?;
            if kind.starts_with("response.") {
                return Err(transport::protocol_fault());
            }
        }
    }

    pub(super) fn begin_turn(&mut self) {
        self.committed_turn = false;
    }

    pub(super) fn is_finished(&self) -> bool {
        // Finish closes the input producer, while the socket still owns every
        // accepted text and completion cue. Close only after those queued
        // deliveries settle; otherwise Finish would drop their receipts.
        self.finished
            && self.spoken.is_empty()
            && self.user_texts.is_empty()
            && self.context_response_pending.is_empty()
            && self.prepared_text.is_none()
            && self.text_turn.is_none()
            && self.context_replacement.is_none()
            && self.replacement_commands.is_empty()
            && self.preempt_frame_pending.is_none()
            && self.controls.is_empty()
    }

    pub(super) fn take_spoken_items(&mut self) -> Vec<String> {
        std::mem::take(&mut self.spoken_items)
    }

    async fn drain_transcripts(&mut self, socket: &mut Socket) -> Result<(), Error> {
        tokio::time::timeout(TRANSCRIPTION_DRAIN, async {
            while !self.pending_asr.is_empty() {
                let (event, _) = transport::receive_unbounded(socket).await?;
                self.observe(&event)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Timeout {
            operation: "transcription_drain",
            millis: TRANSCRIPTION_DRAIN.as_millis() as u64,
        })?
    }

    /// Services microphone input alongside the provider's one socket reader.
    /// A later utterance's commit waits until current tool calls are closed.
    pub(super) async fn receive(
        &mut self,
        socket: &mut Socket,
        responding: bool,
    ) -> Result<(Value, usize), Error> {
        loop {
            if let Some(response_id) = self.preempt_frame_pending.take() {
                return Ok((
                    json!({"type": "agentview.preempt_response", "response_id": response_id}),
                    0,
                ));
            }
            // New text can reach the queue after an earlier response.create
            // but before Qwen assigns its response ID. The socket reader keeps
            // this intent until that response becomes cancellable. Deferring
            // an ACKed item after a VAD race does not set this new-input intent.
            if self.interrupt_for_text {
                if let Some(response_id) = self.decoder.active_response().map(str::to_owned) {
                    // A replacement may already have sent cancellation or
                    // started direct preemption for this response. Formal text
                    // supersedes its queued cue and shares the pending
                    // transition instead of issuing a duplicate cancellation.
                    let replacement_pending = self
                        .context_replacement
                        .as_ref()
                        .is_some_and(|pending| pending.response_id == response_id)
                        || self.preempting_response.as_deref() == Some(response_id.as_str());
                    if !replacement_pending {
                        if self.text_cancelled_response.as_deref() != Some(response_id.as_str()) {
                            transport::send(socket, json!({"type":"response.cancel"}).to_string())
                                .await?;
                            self.publish_context_refresh_event(json!({
                                "type":"agentview.text_response_cancel_sent", "response_id":response_id,
                            }));
                            self.text_cancelled_response = Some(response_id);
                        }
                        self.interrupt_for_text = false;
                    }
                }
            }
            if let Some(item_id) = self.notice_cleanup.pop_front() {
                // An acknowledged optional item lost the race to user speech.
                // Remove it before forwarding more input where possible; its
                // own ACK/error is observed independently and never retried.
                let event_id = format!("discard_{item_id}");
                transport::send(
                    socket,
                    json!({"type":"conversation.item.delete",
                    "event_id":event_id, "item_id":item_id})
                    .to_string(),
                )
                .await?;
                if self.notice_delete_events.len() == ABANDONED_NOTICES {
                    self.notice_delete_events.pop_front();
                }
                self.notice_delete_events.push_back((event_id, item_id));
                continue;
            }
            // The socket reader owns the response and VAD state. A notification
            // received during a reply stays queued until the following normal
            // Frame; a user utterance already in progress takes precedence.
            let idle = !responding
                && !self.active_unpreempted_response()
                && !self.input_speech
                && !self.awaiting_speech_response
                && !self.awaiting_commit;
            let can_speak = idle && !self.spoken_pending;
            if can_speak && !self.user_texts.is_empty() {
                self.prepare_text_frame();
            }
            let refresh_ready = self.mode == Mode::SmartTurnV2
                && can_speak
                && (self.context_refresh_pending || self.prepared_text.is_some());
            let notice_ready = idle
                && self
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.created && !notice.requested);
            let notice_deadline = self
                .notice
                .as_ref()
                .filter(|notice| !notice.created)
                .map_or_else(
                    || Instant::now() + NOTICE_ACK_TIMEOUT,
                    |notice| notice.deadline,
                );
            if self.is_finished() && !responding && !self.spoken_pending {
                return Ok((json!({"type":"agentview.input_finished"}), 0));
            }
            let hold_microphone =
                self.commit_pending || self.awaiting_commit || self.waiting_for_interruption;
            tokio::select! {
                biased;
                // Microphone forwarding may be paused behind an old response,
                // and the server may continuously have audio ready. This
                // separate bounded control lane remains readable in both cases;
                // accepting text can cancel the response that owns that wait.
                control = self.controls.recv(), if !self.controls_closed => match control {
                    Some(TextControl::User(text)) => self.queue_user_text(text),
                    Some(TextControl::Context(text)) => {
                        self.context_refresh_pending = true;
                        self.context_response_pending.push_back(text);
                    }
                    Some(TextControl::Replace(request)) => {
                        self.replacement_commands.push_back(request);
                    }
                    None => self.controls_closed = true,
                },
                result = receive(socket, responding || self.awaiting_commit || self.spoken_pending) => {
                    let (event, bytes) = result?;
                    let (admitted, admitted_bytes) = self.admit(event, bytes)?;
                    if let Some(response_id) = self.preempt_frame_pending.take() {
                        return Ok((
                            json!({"type": "agentview.preempt_response", "response_id": response_id}),
                            0,
                        ));
                    }
                    return Ok((admitted, admitted_bytes));
                }
                // A replacement's target came from a previously consumed event.
                // Poll ready socket events before admitting it, so an already
                // arrived old terminal/new response can retire that target first.
                // Formal text keeps the control branch above and cannot be
                // starved by a continuous stream of ready response audio.
                () = std::future::ready(()), if !self.replacement_commands.is_empty() => {
                    if let Some(request) = self.replacement_commands.pop_front() {
                        self.replace_context_response(socket, request).await?;
                    }
                }
                // The provider may already have detected forwarded voice while
                // our cached state is idle. Consume ready socket events first
                // so that input keeps the turn and this refresh stays queued.
                () = std::future::ready(()), if refresh_ready => {
                    return Ok((json!({"type":"agentview.context_refresh"}), 0));
                }
                () = tokio::time::sleep_until(notice_deadline), if self.notice.as_ref().is_some_and(|notice| !notice.created) => {
                    // The provider did not accept this optional text in time.
                    // Drop only the notification and keep microphone/reply
                    // processing alive; a later matching ACK is cleanup evidence.
                    self.abandon_notice("create_timeout", true);
                }
                () = std::future::ready(()), if notice_ready => {
                    let notice = self.notice.as_mut().expect("acknowledged notification");
                    notice.requested = true;
                    let event_id = notice.response_event_id.clone();
                    transport::send(socket, json!({
                        "type": "response.create", "event_id":event_id,
                    }).to_string()).await?;
                }
                () = std::future::ready(()), if can_speak && !self.spoken.is_empty() => {
                    let spoken = self.spoken.pop_front().expect("queued notification");
                    static NEXT_SPOKEN_ITEM: AtomicU64 = AtomicU64::new(1);
                    let item_id = format!("msg_agentview_notice_{}", NEXT_SPOKEN_ITEM.fetch_add(1, Ordering::Relaxed));
                    let create_event_id = format!("create_{item_id}");
                    let response_event_id = format!("respond_{item_id}");
                    transport::send(socket, json!({
                        "type": "conversation.item.create", "event_id":create_event_id, "item": {
                            "id": item_id, "type": "message", "role": "user",
                            "content": [{"type":"input_text", "text": format!(
                                "这是服务端已生成的通知。现在只逐字朗读下面的通知正文，不回答先前的问题，不调用工具，也不要添加前后说明：\n\n{}", spoken.text,
                            )}],
                        },
                    }).to_string()).await?;
                    self.notice = Some(Notice { item_id, create_event_id, response_event_id,
                        deadline:Instant::now() + NOTICE_ACK_TIMEOUT, created:false, requested:false });
                    self.spoken_pending = true;
                }
                input = self.input.recv(), if !self.finished && !hold_microphone => match input {
                    Some(Input::Append(audio)) => {
                        // Bound the open utterance independently of the ingress queue.
                        if self.mode == Mode::ManualAudio {
                            self.buffered_bytes = self.buffered_bytes.saturating_add(audio.len());
                            if self.buffered_bytes > 4 * 1024 * 1024 {
                                return Err(Error::Limit{name:"manual_audio_buffer_bytes",limit:4*1024*1024,
                                    observed:self.buffered_bytes,fault:Fault::retryable(Code::Limit,Reason::RequestPreparation)});
                            }
                        }
                        transport::send(socket, json!({
                            "type": "input_audio_buffer.append", "audio": audio,
                        }).to_string()).await?;
                    }
                    Some(Input::SetMuted(_)) => {},
                    Some(Input::Speak(spoken)) => self.spoken.push_back(spoken),
                    Some(Input::UserText(text)) => {
                        self.queue_user_text(text);
                    },
                    Some(Input::RefreshContext) => self.context_refresh_pending = true,
                    Some(Input::RefreshContextAndRespond(instruction)) => {
                        self.context_refresh_pending = true;
                        self.context_response_pending.push_back(instruction);
                    }
                    Some(Input::ReplaceContextResponse(request)) => {
                        self.replacement_commands.push_back(request);
                    }
                    Some(Input::Commit) if responding => self.commit_pending = true,
                    Some(Input::Commit) => self.commit(socket).await?,
                    Some(Input::Clear) => {
                        self.buffered_bytes = 0;
                        transport::send(socket, json!({"type": "input_audio_buffer.clear"}).to_string()).await?;
                    }
                    Some(Input::Interrupt(request)) => {
                        // The single socket reader owns the active response. An
                        // old request can arrive just as a newer reply starts.
                        // Drop only that stale control so it never cancels the new reply.
                        if self.decoder.active_response() != Some(request.response_id.as_str()) {
                            let _ = request.result.send(Ok(false));
                        // A replacement or formal-text cancellation/preemption
                        // already owns this exact response's terminal. Refuse
                        // only the duplicate interrupt so it cannot acquire that
                        // control's result.
                        } else if self.interrupt.is_some()
                            || self.context_replacement.is_some()
                            || self.text_cancelled_response.is_some()
                            || self.text_cancel_rejected_response.is_some()
                            || self.preempting_response.is_some()
                        {
                            let _ = request.result.send(Err(Fault::retryable(Code::Unavailable, Reason::UpstreamRejected)));
                        } else {
                            transport::send(socket, json!({"type": "response.cancel"}).to_string()).await?;
                            self.interrupt = Some(request);
                        }
                    }
                    Some(Input::Finish) | None => {
                        self.finished = true;
                        self.input.close();
                        if self.is_finished() && !responding && !self.spoken_pending {
                            // Allow the idle driver to settle pending ASR with its own deadline.
                            if self.mode == Mode::SmartTurnV2 {
                                // Late transcripts are observations and do not prevent shutdown.
                                if let Err(error)=self.drain_transcripts(socket).await {
                                    socket.diagnostics().report(&error);
                                }
                            }
                            return Ok((json!({"type": "agentview.input_finished"}), 0));
                        }
                    }
                }
            }
        }
    }

    fn queue_user_text(&mut self, text: TextRequest) {
        self.received_text_sequence = self.received_text_sequence.wrapping_add(1);
        self.publish_context_refresh_event(json!({
            "type":"agentview.text_input_queued", "correlation":text.correlation,
        }));
        self.user_texts.push_back(text);
        self.context_refresh_pending = true;
        self.interrupt_for_text = true;
    }

    pub(super) fn admit(&mut self, event: Value, bytes: usize) -> Result<(Value, usize), Error> {
        if self.retired_text_rejection(&event) {
            self.events.publish_server_event(Arc::new(event));
            return Ok((json!({"type":"agentview.text_create_retired"}), 0));
        }
        if self.text_response_rejection(&event) {
            self.events.publish_server_event(Arc::new(event.clone()));
            self.clear_preempting_response();
            if let Some(turn) = self.text_turn.take() {
                // A VAD event after this create makes its refusal a speech
                // race, rather than a refusal of the original text input.
                // Keep that ACKed input queued, without inserting it again.
                if turn.speech_sequence != self.speech_sequence {
                    self.defer_unbound_text(turn);
                } else {
                    self.fail_text(
                        turn.request,
                        "provider_rejected",
                        super::output::server_error(&event["error"]),
                    );
                }
            }
            self.context_generation_waiting = None;
            return Ok((json!({"type":"agentview.text_response_rejected"}), 0));
        }
        // This optional response can lose a race after all context ACKs but
        // before the server handles response.create. Only its owned rejection
        // retires the cue and wait; late errors cannot cancel a newer response.
        if let Some((request, current)) = self.context_response_rejection(&event) {
            self.events.publish_server_event(Arc::new(event));
            self.publish_context_refresh_event(json!({
                "type":"agentview.context_response_skipped",
                "provider_session_id":request.provider_session_id,
                "frame_revision":format!("{:?}", request.revision),
                "reason":"provider_rejected",
            }));
            if current {
                self.clear_preempting_response();
                self.context_generation_waiting = None;
                if let Some(turn) = self.text_turn.take() {
                    self.fail_text(
                        turn.request,
                        "provider_rejected",
                        Fault::retryable(Code::Rejected, Reason::RequestPreparation),
                    );
                }
            }
            return Ok((
                json!({"type":"agentview.context_response_rejected", "cancel_wait":current,
                "cue_item_id":if current { request.cue_item } else { None }}),
                0,
            ));
        }
        // Optional notification requests are the only client item/create-response
        // commands outstanding in this media phase. Match an explicit request
        // reference, or its create parameter while waiting for this exact ACK;
        // unrelated provider errors retain their existing failure semantics.
        if let Some(item_id) = self.rejected_notice(&event) {
            self.events.publish_server_event(Arc::new(event));
            if self
                .notice
                .as_ref()
                .is_some_and(|notice| notice.item_id == item_id)
            {
                self.abandon_notice("provider_rejected", false);
            } else {
                tracing::warn!(event = "qwen_spoken_notice_late_rejection", item_id);
            }
            return Ok((json!({"type":"agentview.notice_rejected"}), 0));
        }
        // Optional notice ACKs can arrive while the ordinary Frame writer waits
        // for a Persona/context create or delete ACK. Classify our owned IDs
        // before observation removes their records, then consume only those
        // ACKs so they cannot satisfy a different Frame command's waiter.
        let notice_ack = match event["type"].as_str() {
            Some("conversation.item.created") => event["item"]["id"].as_str().is_some_and(|id| {
                self.notice
                    .as_ref()
                    .is_some_and(|notice| notice.item_id == id)
                    || self
                        .abandoned_notices
                        .iter()
                        .any(|notice| notice.item_id == id)
                    || self.notice_cleanup.iter().any(|item_id| item_id == id)
                    || self
                        .notice_delete_events
                        .iter()
                        .any(|(_, item_id)| item_id == id)
            }),
            Some("conversation.item.deleted") => self
                .notice_delete_events
                .iter()
                .any(|(_, item_id)| Some(item_id.as_str()) == event["item_id"].as_str()),
            _ => false,
        };
        let admitted = self.observe(&event)?;
        if !admitted {
            Ok((json!({"type": "agentview.stale_response_event_ignored"}), 0))
        } else if notice_ack {
            Ok((json!({"type":"agentview.notice_ack"}), 0))
        } else if self.is_cancel_rejection(&event) {
            Ok((json!({"type": "agentview.cancel_rejected"}), 0))
        } else {
            Ok((event, bytes))
        }
    }

    fn rejected_notice(&self, event: &Value) -> Option<String> {
        if event["type"] != "error" {
            return None;
        }
        let reference = event["error"]["event_id"]
            .as_str()
            .or_else(|| event["error"]["request_event_id"].as_str());
        let matched = |notice: &Notice| {
            reference
                .is_some_and(|id| id == notice.create_event_id || id == notice.response_event_id)
        };
        let current = self.notice.as_ref().filter(|notice| {
            matched(notice)
                || (reference.is_none()
                    && !notice.created
                    && event["error"]["param"] == "conversation.item.create")
                || (reference.is_none()
                    && notice.requested
                    && !self.decoder.is_responding()
                    && event["error"]["param"] == "response.create")
        });
        current
            .or_else(|| self.abandoned_notices.iter().find(|notice| matched(notice)))
            .map(|notice| notice.item_id.clone())
            .or_else(|| {
                self.notice_delete_events
                    .iter()
                    .find(|(id, _)| Some(id.as_str()) == reference)
                    .map(|(_, item_id)| item_id.clone())
            })
    }

    fn abandon_notice(&mut self, reason: &'static str, retain_late_ack: bool) {
        if let Some(notice) = self.notice.take() {
            tracing::warn!(
                event = "qwen_spoken_notice_skipped",
                item_id = notice.item_id,
                reason
            );
            if notice.created {
                self.spoken_items
                    .retain(|item_id| *item_id != notice.item_id);
                self.queue_notice_cleanup(notice.item_id);
            } else if retain_late_ack && !notice.created {
                if self.abandoned_notices.len() == ABANDONED_NOTICES {
                    self.abandoned_notices.pop_front();
                }
                self.abandoned_notices.push_back(notice);
            }
        }
        self.spoken_pending = false;
    }

    fn queue_notice_cleanup(&mut self, item_id: String) {
        if self.notice_cleanup.len() < ABANDONED_NOTICES {
            self.notice_cleanup.push_back(item_id);
        } else {
            // Keep confirmed cleanup evidence on the existing response-boundary
            // cleanup path if several late ACKs arrive together.
            self.spoken_items.push(item_id);
        }
    }

    fn is_cancel_rejection(&self, event: &Value) -> bool {
        // Qwen reports optional cancellation failures by parameter or by the
        // replacement's echoed request ID. Consume those observations so a late
        // cancel refusal cannot close the live voice stream; other errors retain
        // the provider's existing fault handling.
        self.mode == Mode::SmartTurnV2
            && event["type"] == "error"
            && (event["error"]["param"] == "response.cancel"
                || event["error"]["event_id"]
                    .as_str()
                    .or_else(|| event["error"]["request_event_id"].as_str())
                    .is_some_and(|id| id.starts_with(REPLACEMENT_CANCEL_PREFIX)))
    }

    async fn commit(&mut self, socket: &mut Socket) -> Result<(), Error> {
        transport::send(
            socket,
            json!({"type": "input_audio_buffer.commit"}).to_string(),
        )
        .await?;
        self.buffered_bytes = 0;
        self.commit_pending = false;
        self.awaiting_commit = true;
        Ok(())
    }
}

fn response_status(status: QwenRealtimeResponseStatus) -> &'static str {
    match status {
        QwenRealtimeResponseStatus::Completed => "completed",
        QwenRealtimeResponseStatus::Cancelled => "cancelled",
        QwenRealtimeResponseStatus::Incomplete => "incomplete",
        QwenRealtimeResponseStatus::Failed => "failed",
    }
}

async fn receive(socket: &mut Socket, bounded: bool) -> Result<(Value, usize), Error> {
    let result = if bounded {
        transport::receive(socket).await
    } else {
        transport::receive_unbounded(socket).await
    };
    if let Ok((event, _)) = &result {
        socket.diagnostics().received(event);
    }
    result
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    #[tokio::test]
    async fn replacement_consumes_ready_terminal_and_new_response_before_matching_its_target() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio::sync::Semaphore;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = url::Url::parse(&format!(
            "http://{}/realtime",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (ready, ready_events) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for event in [
                json!({"type":"response.done", "response":{
                    "id":"ready-old", "status":"completed", "output":[],
                }}),
                json!({"type":"response.created", "response":{
                    "id":"ready-new", "status":"in_progress", "output":[],
                }}),
            ] {
                socket
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        event.to_string().into(),
                    ))
                    .await
                    .unwrap();
            }
            ready.send(()).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err(),
                "the retired target must never send a cancellation for the ready newer response"
            );
        });
        let socket = transport::connect(
            &reqwest::Client::new(),
            &endpoint,
            reqwest::header::HeaderValue::from_static("fixture"),
        )
        .await
        .unwrap();
        let mut socket = Socket::new(socket, None);
        let (mut media, input, mut events) = Media::new(Mode::SmartTurnV2);
        media
            .admit(
                json!({"type":"response.created", "response":{
                    "id":"ready-old", "status":"in_progress", "output":[],
                }}),
                0,
            )
            .unwrap();
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        input
            .send(Input::ReplaceContextResponse(ReplaceContextResponse {
                response_id: "ready-old".into(),
                instruction: TextRequest::queued("使用新状态回答。".into(), permit),
                text_sequence: 0,
            }))
            .await
            .unwrap();
        ready_events.await.unwrap();
        assert_eq!(
            media.receive(&mut socket, true).await.unwrap().0["type"],
            "response.done"
        );
        assert_eq!(
            media.receive(&mut socket, true).await.unwrap().0["response"]["id"],
            "ready-new"
        );
        {
            let receive = media.receive(&mut socket, true);
            tokio::pin!(receive);
            assert!(futures::poll!(&mut receive).is_pending());
        }
        loop {
            let event = events.raw.try_recv().unwrap();
            if event["type"] == "agentview.context_replacement_skipped" {
                assert_eq!(event["reason"], "stale_response");
                break;
            }
            assert_ne!(event["type"], "agentview.context_replacement_cancel_sent");
        }
        assert_eq!(media.decoder.active_response(), Some("ready-new"));
        server.await.unwrap();
    }

    fn notice(id: &str) -> Notice {
        Notice {
            item_id: id.to_owned(),
            create_event_id: format!("create_{id}"),
            response_event_id: format!("respond_{id}"),
            deadline: Instant::now() + NOTICE_ACK_TIMEOUT,
            created: false,
            requested: false,
        }
    }

    fn rejected(event_id: &str) -> Value {
        json!({"type":"error", "error": {
            "type":"invalid_request_error", "code":"invalid_parameter",
            "param":"conversation.item.create", "event_id":event_id,
            "message":"Optional text rejected",
        }})
    }

    #[test]
    fn late_rejection_does_not_discard_a_newer_notice() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        media.notice = Some(notice("old"));
        media.abandon_notice("create_timeout", true);
        media.notice = Some(notice("current"));
        media.spoken_pending = true;

        let (event, _) = media.admit(rejected("create_old"), 10).unwrap();
        assert_eq!(event["type"], "agentview.notice_rejected");
        assert_eq!(media.notice.as_ref().unwrap().item_id, "current");
        assert!(media.spoken_pending);
    }

    #[test]
    fn explicit_other_request_never_matches_optional_parameter_fallback() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        media.notice = Some(notice("current"));
        media.spoken_pending = true;

        assert!(media.admit(rejected("frame_context_create"), 10).is_err());
        assert_eq!(media.notice.as_ref().unwrap().item_id, "current");
        assert!(media.spoken_pending);
    }

    #[test]
    fn rejected_optional_create_keeps_user_input_usable() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        media.notice = Some(notice("optional"));
        media.spoken_pending = true;
        media.admit(rejected("create_optional"), 10).unwrap();
        assert!(media.notice.is_none());
        assert!(!media.spoken_pending);
        media
            .admit(json!({"type":"input_audio_buffer.speech_started"}), 10)
            .unwrap();
        assert!(media.input_speech);
        assert!(media.awaiting_speech_response);
        media
            .admit(
                json!({"type":"input_audio_buffer.speech_stopped", "reason":"turn_invalid"}),
                10,
            )
            .unwrap();
        assert!(!media.input_speech);
        assert!(!media.awaiting_speech_response);
    }

    #[test]
    fn commit_for_an_older_item_keeps_newer_speech_in_progress() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        for item_id in ["first", "second"] {
            media
                .admit(
                    json!({"type":"input_audio_buffer.speech_started", "item_id":item_id}),
                    10,
                )
                .unwrap();
        }
        media
            .admit(
                json!({"type":"input_audio_buffer.committed", "item_id":"first"}),
                10,
            )
            .unwrap();
        assert!(media.input_speech);
        assert!(!media.context_response_available());
    }

    #[test]
    fn speech_after_ack_cleans_the_item_before_optional_generation() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        media.notice = Some(notice("optional"));
        media.spoken_pending = true;
        media
            .admit(
                json!({"type":"conversation.item.created", "item":{"id":"optional"}}),
                10,
            )
            .unwrap();
        assert!(media.notice.as_ref().unwrap().created);
        media
            .admit(json!({"type":"input_audio_buffer.speech_started"}), 10)
            .unwrap();
        assert!(media.notice.is_none());
        assert!(!media.spoken_pending);
        assert!(media.spoken_items.is_empty());
        assert_eq!(media.notice_cleanup.front().unwrap(), "optional");
    }

    #[test]
    fn late_optional_acks_cannot_satisfy_ordinary_frame_waiters() {
        let (mut media, _input, _events) = Media::new(Mode::SmartTurnV2);
        media.notice = Some(notice("abandoned"));
        media.abandon_notice("create_timeout", true);
        media.notice = Some(notice("current"));
        media.spoken_pending = true;
        let (late_create, _) = media
            .admit(
                json!({"type":"conversation.item.created", "item":{"id":"abandoned"}}),
                10,
            )
            .unwrap();
        assert_eq!(late_create["type"], "agentview.notice_ack");
        assert_eq!(media.notice_cleanup.pop_front().unwrap(), "abandoned");
        media
            .notice_delete_events
            .push_back(("discard_abandoned".into(), "abandoned".into()));
        let (late_delete, _) = media
            .admit(
                json!({"type":"conversation.item.deleted", "item_id":"abandoned"}),
                10,
            )
            .unwrap();
        assert_eq!(late_delete["type"], "agentview.notice_ack");
        assert!(media.notice_delete_events.is_empty());
        assert_eq!(media.notice.as_ref().unwrap().item_id, "current");
        assert!(media.spoken_pending);

        for event in [
            json!({"type":"conversation.item.created", "item":{"id":"frame_context"}}),
            json!({"type":"conversation.item.deleted", "item_id":"ordinary_transient"}),
        ] {
            assert_eq!(media.admit(event.clone(), 10).unwrap().0, event);
        }
    }
}
