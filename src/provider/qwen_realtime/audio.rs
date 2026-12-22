//! Typed media events and PCM16 encoding for Qwen Realtime.

use std::collections::VecDeque;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;

use crate::component::execution::{
    ReactionPortFault, ReactionPortFaultCode, ReactionPortFaultReason,
};

use super::{error::Error, output::server_error, transport::observed as transport};

/// Sample rate for signed little-endian mono PCM16 input.
pub const QWEN_REALTIME_INPUT_SAMPLE_RATE_HZ: u32 = 16_000;
/// Sample rate for signed little-endian mono PCM16 output.
pub const QWEN_REALTIME_OUTPUT_SAMPLE_RATE_HZ: u32 = 24_000;
/// Maximum accepted PCM16 bytes in one append operation.
pub const QWEN_REALTIME_MAX_INPUT_CHUNK_BYTES: usize = 32 * 1024;
const MAX_RETIRED_RESPONSES: usize = 32;

#[derive(Default)]
pub(super) struct AudioDecoder {
    active_response: Option<String>,
    retired_responses: VecDeque<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AudioDecodeOutcome {
    None,
    Event(QwenRealtimeAudioEvent),
    Preempted {
        preempted_response_id: String,
        started_response_id: String,
    },
    StaleResponse {
        response_id: String,
        event_type: String,
    },
}

/// Terminal state reported by the server for one response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QwenRealtimeResponseStatus {
    Completed,
    Cancelled,
    Incomplete,
    Failed,
}

/// Typed media and turn events from a persistent Qwen Realtime session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QwenRealtimeAudioEvent {
    InputCommitted {
        item_id: String,
    },
    InputTranscriptDelta {
        item_id: String,
        content_index: u64,
        /// The transcript prefix the recognizer has confirmed.
        text: String,
        /// The current provisional suffix, which later events can revise.
        stash: String,
    },
    InputTranscriptDone {
        item_id: String,
        content_index: u64,
        transcript: String,
    },
    InputTranscriptFailed {
        item_id: String,
        error: ReactionPortFault,
    },
    ResponseStarted {
        response_id: String,
    },
    AudioDelta {
        response_id: String,
        item_id: String,
        content_index: u64,
        sample_rate_hz: u32,
        pcm16: Vec<u8>,
    },
    AudioDone {
        response_id: String,
        item_id: String,
        content_index: u64,
    },
    OutputTranscriptDelta {
        response_id: String,
        item_id: String,
        content_index: u64,
        delta: String,
    },
    OutputTranscriptDone {
        response_id: String,
        item_id: String,
        content_index: u64,
        transcript: String,
    },
    OutputTextDelta {
        response_id: String,
        item_id: String,
        content_index: u64,
        delta: String,
    },
    OutputTextDone {
        response_id: String,
        item_id: String,
        content_index: u64,
        text: String,
    },
    ResponseEnded {
        response_id: String,
        status: QwenRealtimeResponseStatus,
        error: Option<ReactionPortFault>,
    },
}

impl AudioDecoder {
    pub(super) fn is_responding(&self) -> bool {
        self.active_response.is_some()
    }

    pub(super) fn active_response(&self) -> Option<&str> {
        self.active_response.as_deref()
    }

    pub(super) fn is_retired_response(&self, response_id: &str) -> bool {
        self.retired_responses
            .iter()
            .any(|retired| retired == response_id)
    }

    fn retire_response(&mut self, response_id: String) {
        self.retired_responses
            .retain(|retired| retired != &response_id);
        if self.retired_responses.len() == MAX_RETIRED_RESPONSES {
            self.retired_responses.pop_front();
        }
        self.retired_responses.push_back(response_id);
    }

    // Qwen owns the wire response lifecycle and, during `smart_turn_v2`
    // preemption, emits a new `response.created` without first emitting the
    // superseded response's `response.done`. Residual chunks or a late
    // `response.done` for a recently retired response may also arrive in
    // transit. Without distinguishing implicit preemption / retired IDs from
    // genuinely malformed or uncorrelated payloads, a valid preemption would
    // tear down the live WebSocket or play stale audio after `ResponseEnded`.
    // Preemption closes the former response as `Cancelled` before starting the
    // replacement, and retired-response events are observed and ignored.
    pub(super) fn decode(&mut self, event: &Value) -> Result<AudioDecodeOutcome, Error> {
        let kind = string(event, "type")?;
        let decoded = match kind.as_str() {
            "input_audio_buffer.committed" => QwenRealtimeAudioEvent::InputCommitted {
                item_id: identity(event, "item_id")?,
            },
            "conversation.item.input_audio_transcription.delta" => {
                QwenRealtimeAudioEvent::InputTranscriptDelta {
                    item_id: identity(event, "item_id")?,
                    content_index: event
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .ok_or_else(transport::protocol_fault)?,
                    text: string(event, "text")?,
                    stash: string(event, "stash")?,
                }
            }
            "conversation.item.input_audio_transcription.completed" => {
                QwenRealtimeAudioEvent::InputTranscriptDone {
                    item_id: identity(event, "item_id")?,
                    content_index: event
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .ok_or_else(transport::protocol_fault)?,
                    transcript: string(event, "transcript")?,
                }
            }
            "conversation.item.input_audio_transcription.failed" => {
                QwenRealtimeAudioEvent::InputTranscriptFailed {
                    item_id: identity(event, "item_id")?,
                    error: server_error(&event["error"]),
                }
            }
            "error" => {
                return Err(Error::PeerError {
                    fault: server_error(&event["error"]),
                    event: event.clone(),
                })
            }
            "response.created" => {
                let response_id = identity(&event["response"], "id")?;
                if string(&event["response"], "status")? != "in_progress" {
                    return Err(transport::protocol_fault());
                }
                // Why check: Qwen maintains active response creation across
                // client `response.create` preemption and server VAD turns.
                // Duplicate `response.created` for the already active ID must
                // not emit a second `ResponseStarted`; a new ID while an older
                // response has not emitted `response.done` means Qwen
                // implicitly preempted the older response. Failing here would
                // disconnect the live voice WebSocket instead of switching to
                // the new reply. Duplicate active IDs are observed and ignored;
                // new IDs retire the old response as `Cancelled` and start the
                // replacement.
                if self.active_response.as_deref() == Some(response_id.as_str()) {
                    return Ok(AudioDecodeOutcome::StaleResponse {
                        response_id,
                        event_type: kind,
                    });
                }
                self.retired_responses
                    .retain(|retired| retired != &response_id);
                if let Some(preempted) = self.active_response.replace(response_id.clone()) {
                    self.retire_response(preempted.clone());
                    return Ok(AudioDecodeOutcome::Preempted {
                        preempted_response_id: preempted,
                        started_response_id: response_id,
                    });
                }
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
            }
            "response.done" => {
                let response = &event["response"];
                let response_id = identity(response, "id")?;
                // Why check: `active_response` and `retired_responses` track
                // server responses across preemption boundaries. A delayed
                // `response.done` for an already preempted/retired response
                // can arrive after the next response has started; treating it
                // as a fatal protocol error would drop the live session, while
                // admitting it would prematurely end the new response. Ignore
                // and observe retired IDs; keep unknown IDs as protocol faults.
                if self.active_response.as_deref() != Some(response_id.as_str()) {
                    if self.is_retired_response(&response_id) {
                        return Ok(AudioDecodeOutcome::StaleResponse {
                            response_id,
                            event_type: kind,
                        });
                    }
                    return Err(transport::protocol_fault());
                }
                let status = match string(response, "status")?.as_str() {
                    "completed" => QwenRealtimeResponseStatus::Completed,
                    "cancelled" => QwenRealtimeResponseStatus::Cancelled,
                    "incomplete" => QwenRealtimeResponseStatus::Incomplete,
                    "failed" => QwenRealtimeResponseStatus::Failed,
                    _ => return Err(transport::protocol_fault()),
                };
                let error = (status == QwenRealtimeResponseStatus::Failed)
                    .then(|| server_error(&response["status_details"]["error"]));
                self.active_response = None;
                self.retire_response(response_id.clone());
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    error,
                }
            }
            "response.audio.delta"
            | "response.audio.done"
            | "response.audio_transcript.delta"
            | "response.audio_transcript.done"
            | "response.text.delta"
            | "response.text.done" => {
                let response_id = identity(event, "response_id")?;
                // Why check: Trailing media/transcript chunks from a preempted
                // or completed response can arrive on the socket after local
                // ownership moved to the newer response. Playing them would
                // leak cancelled speech into the new answer, while failing
                // `audio_response_id_mismatch` would drop the WebSocket.
                // Observe and discard chunks belonging to `retired_responses`;
                // retain `audio_response_id_mismatch` for never-started IDs.
                if self.active_response.as_deref() != Some(response_id.as_str()) {
                    if self.is_retired_response(&response_id) {
                        return Ok(AudioDecodeOutcome::StaleResponse {
                            response_id,
                            event_type: kind,
                        });
                    }
                    return Err(transport::protocol_error(
                        "audio_response_id_mismatch",
                        serde_json::json!({}),
                    ));
                }
                let item_id = identity(event, "item_id")?;
                let content_index = event
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .ok_or_else(transport::protocol_fault)?;
                match kind.as_str() {
                    "response.audio.delta" => {
                        let pcm16 = STANDARD
                            .decode(string(event, "delta")?)
                            .map_err(|_| transport::protocol_fault())?;
                        if pcm16.is_empty() || pcm16.len() % 2 != 0 {
                            return Err(transport::protocol_fault());
                        }
                        QwenRealtimeAudioEvent::AudioDelta {
                            response_id,
                            item_id,
                            content_index,
                            sample_rate_hz: QWEN_REALTIME_OUTPUT_SAMPLE_RATE_HZ,
                            pcm16,
                        }
                    }
                    "response.audio.done" => QwenRealtimeAudioEvent::AudioDone {
                        response_id,
                        item_id,
                        content_index,
                    },
                    "response.audio_transcript.delta" => {
                        QwenRealtimeAudioEvent::OutputTranscriptDelta {
                            response_id,
                            item_id,
                            content_index,
                            delta: string(event, "delta")?,
                        }
                    }
                    "response.audio_transcript.done" => {
                        QwenRealtimeAudioEvent::OutputTranscriptDone {
                            response_id,
                            item_id,
                            content_index,
                            transcript: string(event, "transcript")?,
                        }
                    }
                    "response.text.delta" => QwenRealtimeAudioEvent::OutputTextDelta {
                        response_id,
                        item_id,
                        content_index,
                        delta: string(event, "delta")?,
                    },
                    "response.text.done" => QwenRealtimeAudioEvent::OutputTextDone {
                        response_id,
                        item_id,
                        content_index,
                        text: string(event, "text")?,
                    },
                    _ => return Err(transport::protocol_fault()),
                }
            }
            _ if kind.starts_with("response.") => {
                // Why check: Non-audio `response.*` envelopes (`output_item.*`,
                // `content_part.*`, `function_call_arguments.*`) for a retired
                // response would otherwise pass through `Media` into `InFlight`
                // and fail `Decoder::response_matches` on the new response.
                // Observe and filter retired IDs here so only active response
                // envelopes advance to the reaction decoder.
                if let Some(response_id) = event
                    .get("response_id")
                    .and_then(Value::as_str)
                    .or_else(|| event["response"]["id"].as_str())
                {
                    if self.active_response.as_deref() != Some(response_id)
                        && self.is_retired_response(response_id)
                    {
                        return Ok(AudioDecodeOutcome::StaleResponse {
                            response_id: response_id.to_owned(),
                            event_type: kind,
                        });
                    }
                }
                return Ok(AudioDecodeOutcome::None);
            }
            _ => return Ok(AudioDecodeOutcome::None),
        };
        Ok(AudioDecodeOutcome::Event(decoded))
    }
}

pub(super) fn encode_pcm16(pcm16: &[u8]) -> Result<String, ReactionPortFault> {
    if pcm16.is_empty() || pcm16.len() % 2 != 0 || pcm16.len() > QWEN_REALTIME_MAX_INPUT_CHUNK_BYTES
    {
        return Err(ReactionPortFault::retryable(
            ReactionPortFaultCode::Rejected,
            ReactionPortFaultReason::RequestPreparation,
        ));
    }
    Ok(STANDARD.encode(pcm16))
}

fn string(value: &Value, key: &str) -> Result<String, Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            transport::protocol_error("required_string_field", serde_json::json!({"field":key}))
        })
}

fn identity(value: &Value, key: &str) -> Result<String, Error> {
    let value = string(value, key)?;
    if value.is_empty() {
        return Err(transport::protocol_fault());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_transcript_delta_preserves_confirmed_and_provisional_text() {
        let mut decoder = AudioDecoder::default();
        let event = decoder
            .decode(&json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "item_id": "input-1",
                "content_index": 0,
                "text": "你好",
                "stash": "世界",
            }))
            .unwrap();
        assert_eq!(
            event,
            AudioDecodeOutcome::Event(QwenRealtimeAudioEvent::InputTranscriptDelta {
                item_id: "input-1".to_owned(),
                content_index: 0,
                text: "你好".to_owned(),
                stash: "世界".to_owned(),
            })
        );
    }

    #[test]
    fn input_transcription_can_finish_after_response_ends() {
        let mut decoder = AudioDecoder::default();
        decoder
            .decode(&json!({
                "type": "response.created",
                "response": {"id": "response-1", "status": "in_progress"},
            }))
            .unwrap();
        decoder
            .decode(&json!({
                "type": "response.done",
                "response": {"id": "response-1", "status": "completed"},
            }))
            .unwrap();
        let event = decoder
            .decode(&json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "item_id": "input-1",
                "content_index": 0,
                "transcript": "你好世界",
            }))
            .unwrap();
        assert_eq!(
            event,
            AudioDecodeOutcome::Event(QwenRealtimeAudioEvent::InputTranscriptDone {
                item_id: "input-1".to_owned(),
                content_index: 0,
                transcript: "你好世界".to_owned(),
            })
        );
        assert!(matches!(
            decoder
                .decode(&json!({
                    "type": "response.created",
                    "response": {"id": "response-2", "status": "in_progress"},
                }))
                .unwrap(),
            AudioDecodeOutcome::Event(QwenRealtimeAudioEvent::ResponseStarted { response_id })
                if response_id == "response-2"
        ));
    }

    #[test]
    fn preempting_response_created_retires_active_response_and_ignores_residual_events() {
        let mut decoder = AudioDecoder::default();
        assert_eq!(
            decoder
                .decode(&json!({
                    "type": "response.created",
                    "response": {"id": "resp-1", "status": "in_progress"},
                }))
                .unwrap(),
            AudioDecodeOutcome::Event(QwenRealtimeAudioEvent::ResponseStarted {
                response_id: "resp-1".to_owned(),
            })
        );
        assert_eq!(
            decoder
                .decode(&json!({
                    "type": "response.created",
                    "response": {"id": "resp-2", "status": "in_progress"},
                }))
                .unwrap(),
            AudioDecodeOutcome::Preempted {
                preempted_response_id: "resp-1".to_owned(),
                started_response_id: "resp-2".to_owned(),
            }
        );
        assert_eq!(decoder.active_response(), Some("resp-2"));
        for stale in [
            json!({
                "type": "response.audio.delta",
                "response_id": "resp-1",
                "item_id": "item-1",
                "content_index": 0,
                "delta": "AAAA",
            }),
            json!({
                "type": "response.audio_transcript.done",
                "response_id": "resp-1",
                "item_id": "item-1",
                "content_index": 0,
                "transcript": "旧回答",
            }),
            json!({
                "type": "response.output_item.done",
                "response_id": "resp-1",
                "output_index": 0,
                "item": {"id": "item-1"},
            }),
            json!({
                "type": "response.done",
                "response": {"id": "resp-1", "status": "completed"},
            }),
        ] {
            let expected_type = stale["type"].as_str().unwrap().to_owned();
            assert_eq!(
                decoder.decode(&stale).unwrap(),
                AudioDecodeOutcome::StaleResponse {
                    response_id: "resp-1".to_owned(),
                    event_type: expected_type,
                }
            );
        }
        assert_eq!(decoder.active_response(), Some("resp-2"));
        assert!(decoder
            .decode(&json!({
                "type": "response.audio.done",
                "response_id": "never-started-response",
                "item_id": "item-x",
                "content_index": 0,
            }))
            .is_err());
    }
}
