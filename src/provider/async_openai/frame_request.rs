//! Frame-native OpenAI Responses request state.
//!
//! This module owns only provider wire continuation and compact canonical
//! coverage proofs. It never retains a Component projection, shared canonical
//! history, semantic diff baseline, or ToolOutput staging.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    component::execution::{
        reaction::{Frame, FrameBasis, FrameRevision},
        ToolDefinition,
    },
    provider::codex_http_v1::{CodexHttpV1Encoder, CodexHttpV1Error},
    transcript::{CanonicalInputItem, InstructionAuthority},
};

use super::parallel_compaction::CompactionSource;
use super::reaction_fault::OpenAiFailureClass;

const PREFIX_PROOF_DOMAIN: &[u8] = b"agentview:openai-responses:canonical-prefix:v1";
const COMPACTION_INSTRUCTIONS_PROOF_DOMAIN: &[u8] =
    b"agentview:openai-responses:compaction-instructions:v1";
const ARK_WIRE_PREFIX_PROOF_DOMAIN: &[u8] = b"agentview:openai-responses:ark-wire-prefix:v1";

/// Versioned binding between a compacted window and the normalized System
/// instructions in effect when it was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompactionInstructionsProof([u8; 32]);

impl CompactionInstructionsProof {
    fn for_normalized_instructions(instructions: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(COMPACTION_INSTRUCTIONS_PROOF_DOMAIN);
        hasher.update(instructions.as_bytes());
        Self(hasher.finalize().into())
    }
}

/// Versioned proof that one wire snapshot represents an exact canonical prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CanonicalPrefixProof {
    item_count: usize,
    digest: [u8; 32],
}

impl CanonicalPrefixProof {
    fn empty() -> Self {
        Self {
            item_count: 0,
            digest: Sha256::digest(PREFIX_PROOF_DOMAIN).into(),
        }
    }

    fn extended(self, item: &CanonicalInputItem) -> Result<Self, ResponsesFrameRequestFault> {
        let encoded = serde_json_canonicalizer::to_vec(item)
            .map_err(|_| ResponsesFrameRequestFault::Canonicalization)?;
        let item_bytes = u64::try_from(encoded.len())
            .map_err(|_| ResponsesFrameRequestFault::Canonicalization)?;
        let item_count = self
            .item_count
            .checked_add(1)
            .ok_or(ResponsesFrameRequestFault::Canonicalization)?;
        let mut hasher = Sha256::new();
        hasher.update(PREFIX_PROOF_DOMAIN);
        hasher.update(self.digest);
        hasher.update(item_bytes.to_be_bytes());
        hasher.update(encoded);
        Ok(Self {
            item_count,
            digest: hasher.finalize().into(),
        })
    }

    fn extend<'a>(
        mut self,
        items: impl IntoIterator<Item = &'a CanonicalInputItem>,
    ) -> Result<Self, ResponsesFrameRequestFault> {
        for item in items {
            self = self.extended(item)?;
        }
        Ok(self)
    }

    #[cfg(test)]
    pub(super) const fn item_count(self) -> usize {
        self.item_count
    }
}

/// Provider wire snapshot accepted at one Frame revision.
#[derive(Debug, Clone)]
pub(super) struct ResponsesFrameRequestState {
    revision: FrameRevision,
    wire_input: Vec<Value>,
    instructions: String,
    accepted_prefix: CanonicalPrefixProof,
    wire_coverage: CanonicalPrefixProof,
    compaction_instructions: Option<CompactionInstructionsProof>,
    pending_calls: BTreeMap<u64, PendingWireCall>,
    last_output_index: Option<u64>,
    ark_cache: Option<ArkCacheState>,
    temporary_parent: Option<TemporaryArkParent>,
}

/// A temporary lineage freezes either a stored remote prefix or a validated
/// local window. Child outputs remain scratch and never replace that parent.
#[derive(Debug, Clone)]
struct TemporaryArkParent {
    lineage: TemporaryArkLineage,
    wire_input: Vec<Value>,
    instructions: String,
    tools: Vec<ToolDefinition>,
    parallel_tool_calls: bool,
}

#[derive(Debug, Clone)]
enum TemporaryArkLineage {
    Remote(ArkCachedResponse),
    Local(ArkWirePrefixProof),
}

impl TemporaryArkParent {
    fn is_usable(&self) -> bool {
        let proof = match &self.lineage {
            TemporaryArkLineage::Remote(response) if response.is_live() => response.covered_wire,
            TemporaryArkLineage::Local(proof) => *proof,
            TemporaryArkLineage::Remote(_) => return false,
        };
        proof.item_count == self.wire_input.len() && proof.matches(&self.wire_input)
    }

    fn previous_response(&self) -> Option<(&str, usize)> {
        match &self.lineage {
            TemporaryArkLineage::Remote(response) => {
                Some((response.id.as_str(), self.wire_input.len()))
            }
            TemporaryArkLineage::Local(_) => None,
        }
    }
}

/// Request policy and validated remote or intentionally unstored checkpoint.
/// A remote cursor can precede a locally retained suffix from request-only
/// turns; raw ephemeral input never belongs to either retained section.
#[derive(Debug, Clone)]
struct ArkCacheState {
    tools: Vec<ToolDefinition>,
    parallel_tool_calls: bool,
    response: Option<ArkCachedResponse>,
    store_current_response: bool,
    /// Set only by the validated terminal envelope of an intentionally
    /// unstored request. A pending or failed request cannot bootstrap a fork.
    local_checkpoint: Option<ArkWirePrefixProof>,
}

#[derive(Debug, Clone)]
struct ArkCachedResponse {
    id: String,
    expire_at: Option<u64>,
    covered_wire: ArkWirePrefixProof,
}

/// Bind the completed remote response to its exact retained wire prefix,
/// including private output that has no canonical transcript counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArkWirePrefixProof {
    item_count: usize,
    digest: [u8; 32],
}

impl ArkWirePrefixProof {
    fn for_items(input: &[Value]) -> Option<Self> {
        let encoded = serde_json_canonicalizer::to_vec(&input).ok()?;
        let mut hasher = Sha256::new();
        hasher.update(ARK_WIRE_PREFIX_PROOF_DOMAIN);
        hasher.update(encoded);
        Some(Self {
            item_count: input.len(),
            digest: hasher.finalize().into(),
        })
    }

    fn matches(self, input: &[Value]) -> bool {
        input
            .get(..self.item_count)
            .and_then(Self::for_items)
            .is_some_and(|observed| observed == self)
    }
}

impl ArkCachedResponse {
    fn is_live(&self) -> bool {
        self.expire_at.is_none_or(|expiry| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|now| now.as_secs() < expiry)
        })
    }
}

#[derive(Debug, Clone)]
struct PendingWireCall {
    call_id: String,
    wire_item: Value,
}

impl ResponsesFrameRequestState {
    pub(super) fn make_temporary(
        &mut self,
        encoder: &CodexHttpV1Encoder,
    ) -> Result<(), ResponsesFrameRequestFault> {
        if !encoder.session_caching_enabled() {
            return Ok(());
        }
        if !self.is_forkable() {
            return Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable);
        }
        if let Some(parent) = &self.temporary_parent {
            return (parent.is_usable()
                && parent.instructions == self.instructions
                && self.wire_input.starts_with(&parent.wire_input))
            .then_some(())
            .ok_or(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable);
        }
        let cache = self
            .ark_cache
            .as_ref()
            .ok_or(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)?;
        let (lineage, prefix_len) = match &cache.response {
            Some(response)
                if response.is_live() && response.covered_wire.matches(&self.wire_input) =>
            {
                (
                    TemporaryArkLineage::Remote(response.clone()),
                    response.covered_wire.item_count,
                )
            }
            // A bad remote parent never silently becomes a local checkpoint.
            Some(_) => return Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable),
            None => {
                let proof = cache
                    .local_checkpoint
                    .filter(|proof| {
                        !cache.store_current_response
                            && proof.item_count == self.wire_input.len()
                            && proof.matches(&self.wire_input)
                    })
                    .ok_or(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)?;
                (TemporaryArkLineage::Local(proof), proof.item_count)
            }
        };
        let covered_input = self
            .wire_input
            .get(..prefix_len)
            .ok_or(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)?;
        self.temporary_parent = Some(TemporaryArkParent {
            lineage,
            wire_input: covered_input.to_vec(),
            instructions: self.instructions.clone(),
            tools: cache.tools.clone(),
            parallel_tool_calls: cache.parallel_tool_calls,
        });
        self.ark_cache = None;
        Ok(())
    }

    /// Only closed, sealed wire windows can become an independent session.
    /// Live stream state is never stored here, and its recovery fence is
    /// checked separately by the port before copying this snapshot.
    pub(super) fn is_forkable(&self) -> bool {
        self.pending_calls.is_empty()
            && self.wire_input.iter().all(|item| {
                match item.get("status").and_then(Value::as_str) {
                    Some("in_progress") => false,
                    // Canonical interrupted assistant text is closed history,
                    // encoded with its explicit interruption boundary. It is
                    // distinct from an unfinished provider-private artifact.
                    Some("incomplete") => {
                        item.get("type").and_then(Value::as_str) == Some("message")
                    }
                    _ => true,
                }
            })
    }

    pub(super) fn is_compacted(&self) -> bool {
        self.compaction_instructions.is_some()
    }

    /// The source is from the previous accepted window. Keep the newest item
    /// and any unresolved call/partial tail outside the closed prefix.
    pub(super) fn compaction_source(&self) -> Option<CompactionSource> {
        let limit = self.wire_input.len().checked_sub(1)?;
        let mut pending = HashSet::new();
        let mut cut = 0;
        for (index, item) in self.wire_input.iter().take(limit).enumerate() {
            if item
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status == "in_progress" || status == "incomplete")
            {
                break;
            }
            match item.get("type").and_then(Value::as_str) {
                Some("function_call") => {
                    pending.insert(item.get("call_id")?.as_str()?);
                }
                Some("function_call_output") if !pending.remove(item.get("call_id")?.as_str()?) => {
                    return None;
                }
                _ => {}
            }
            if pending.is_empty() {
                cut = index + 1;
            }
        }
        if cut == 0 {
            return None;
        }
        CompactionSource::new(self.wire_input[..cut].to_vec(), self.instructions.clone())
    }

    pub(super) fn with_parallel_compaction(
        &self,
        source: &CompactionSource,
        output: &[Value],
        frame: &Frame,
        encoder: &CodexHttpV1Encoder,
    ) -> Result<Option<Self>, ResponsesFrameRequestFault> {
        if self.instructions != source.instructions
            || !self.wire_input.starts_with(&source.input)
            || matches!(frame.basis(), FrameBasis::Full)
                && frame_system_instructions(frame, encoder)? != source.instructions
        {
            return Ok(None);
        }
        let mut state = self.clone();
        state.ark_cache = None;
        state.wire_input = output
            .iter()
            .cloned()
            .chain(self.wire_input[source.input.len()..].iter().cloned())
            .collect();
        state.compaction_instructions = Some(
            CompactionInstructionsProof::for_normalized_instructions(&self.instructions),
        );
        Ok(Some(state))
    }

    #[cfg(test)]
    pub(super) fn prepare(
        previous: Option<&Self>,
        frame: &Frame,
        encoder: &CodexHttpV1Encoder,
        max_serialized_request_body_bytes: usize,
    ) -> Result<PreparedResponsesFrameRequest, ResponsesFrameRequestFault> {
        Self::prepare_with_measurements(
            previous,
            frame,
            encoder,
            max_serialized_request_body_bytes,
            &mut None,
        )
    }

    /// Collect the exact serialized size before the existing context gate,
    /// including when that gate rejects. Measurements never retain body text.
    pub(super) fn prepare_with_measurements(
        previous: Option<&Self>,
        frame: &Frame,
        encoder: &CodexHttpV1Encoder,
        max_serialized_request_body_bytes: usize,
        request_body_bytes: &mut Option<usize>,
    ) -> Result<PreparedResponsesFrameRequest, ResponsesFrameRequestFault> {
        *request_body_bytes = None;
        let encoder = frame
            .submission()
            .decision()
            .map(|decision| Cow::Owned(encoder.for_decision(decision)))
            .unwrap_or(Cow::Borrowed(encoder));
        let encoder = encoder.as_ref();
        let all_items = ordered_frame_items(frame);
        let system = frame_system_instructions(frame, encoder)?;

        let (mut state, skip) = match frame.basis() {
            FrameBasis::Full => Self::prepare_full_base(previous, frame, &all_items, system)?,
            FrameBasis::DeltaFrom(base) => {
                Self::prepare_delta_base(previous, frame, base, &all_items)?
            }
        };

        for item in all_items.iter().skip(skip) {
            state.lower_and_append(item, encoder)?;
        }
        state.accepted_prefix = match frame.basis() {
            FrameBasis::Full => CanonicalPrefixProof::empty().extend(all_items.iter().copied())?,
            FrameBasis::DeltaFrom(_) => previous
                .expect("Delta base was validated")
                .accepted_prefix
                .extend(all_items.iter().copied())?,
        };
        state.wire_coverage = state.accepted_prefix;
        state.revision = frame.revision();
        state.last_output_index = None;

        // Ephemeral prompts are the last input of this exact request. Keep them
        // outside the accepted wire window, canonical proofs, and compaction
        // source so a later request cannot replay an earlier prompt value.
        let request_input = if frame.submission().ephemeral().is_empty() {
            Cow::Borrowed(state.wire_input.as_slice())
        } else {
            let mut input = state.wire_input.clone();
            for item in frame.submission().ephemeral() {
                let (instructions, values) = encoder
                    .lower_canonical_item(item)
                    .map_err(ResponsesFrameRequestFault::Encoding)?
                    .into_parts();
                if instructions.is_some() {
                    return Err(ResponsesFrameRequestFault::UnexpectedSystemItem);
                }
                input.extend(values);
            }
            Cow::Owned(input)
        };

        let has_ephemeral = !frame.submission().ephemeral().is_empty();
        let tools = frame.submission().tools().definitions();
        let temporary_response = if let Some(parent) = &state.temporary_parent {
            if !parent.is_usable()
                || parent.instructions != state.instructions
                || parent.tools != tools
                || parent.parallel_tool_calls != encoder.parallel_tool_calls_enabled()
                || !state.wire_input.starts_with(&parent.wire_input)
            {
                return Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable);
            }
            parent.previous_response()
        } else {
            None
        };
        // The accepted Frame owns the current System/tool snapshot, while the
        // stored upstream response covers only its completed wire prefix. A
        // changed snapshot or unsealed prefix must upload the full current
        // context so the model cannot inherit old instructions or omit new tool
        // definitions. A mismatch discards only this request's cache reuse.
        let inherited_cache = previous
            .filter(|previous| {
                encoder.session_caching_enabled()
                    && matches!(frame.basis(), FrameBasis::DeltaFrom(_))
                    && state.instructions == previous.instructions
            })
            .and_then(|previous| {
                let cache = previous.ark_cache.as_ref()?;
                let response = cache.response.as_ref()?;
                (cache.tools == tools
                    && cache.parallel_tool_calls == encoder.parallel_tool_calls_enabled()
                    && response.is_live()
                    && response.covered_wire.matches(&state.wire_input))
                .then_some(cache)
            });
        let previous_response = temporary_response.or_else(|| {
            inherited_cache.and_then(|cache| {
                let response = cache.response.as_ref()?;
                Some((response.id.as_str(), response.covered_wire.item_count))
            })
        });
        // Request-only input must not enter the stored remote chain. Keep a
        // compatible completed parent and upload every durable item after its
        // exact coverage boundary, followed by this request's ephemeral input.
        let request_encoder =
            if previous_response.is_none() && (has_ephemeral || state.temporary_parent.is_some()) {
                Cow::Owned(encoder.without_session_caching())
            } else {
                Cow::Borrowed(encoder)
            };
        let upload_input = match previous_response {
            Some((_, prefix_len)) => &request_input[prefix_len..],
            None => request_input.as_ref(),
        };
        let request_body = if let Some((parent_id, _)) =
            previous_response.filter(|_| state.temporary_parent.is_some() || has_ephemeral)
        {
            request_encoder.encode_temporary_frame_request_bounded(
                upload_input,
                tools,
                parent_id,
                max_serialized_request_body_bytes,
            )
        } else {
            request_encoder.encode_frame_request_with_previous_response_id_bounded(
                upload_input,
                &state.instructions,
                tools,
                previous_response.map(|(id, _)| id),
                max_serialized_request_body_bytes,
            )
        }
        .map_err(ResponsesFrameRequestFault::Encoding)?;

        *request_body_bytes = Some(request_body.len());
        // Upload bytes and model context are different budgets: cached history
        // and inherited tool definitions still occupy the context window.
        let context_bytes = if previous_response.is_some() {
            request_encoder
                .encoded_frame_context_bytes(&request_input, &state.instructions, tools)
                .map_err(ResponsesFrameRequestFault::Encoding)?
        } else {
            request_body.len()
        };
        state.ark_cache = if encoder.session_caching_enabled() && state.temporary_parent.is_none() {
            Some(ArkCacheState {
                tools: tools.to_vec(),
                parallel_tool_calls: encoder.parallel_tool_calls_enabled(),
                response: if has_ephemeral {
                    inherited_cache.and_then(|cache| cache.response.clone())
                } else {
                    None
                },
                store_current_response: !has_ephemeral,
                local_checkpoint: None,
            })
        } else {
            None
        };

        // Capacity metadata drives compaction policy. UTF-8/JSON bytes are not
        // tokenizer counts and must never reject an otherwise encodable Frame.
        frame
            .prepared_profile()
            .constraints
            .context_window
            .tokens()
            .ok_or(ResponsesFrameRequestFault::MissingContextWindow)?;

        Ok(PreparedResponsesFrameRequest {
            request_body,
            context_bytes,
            cache_continuation: previous_response.is_some(),
            dashscope_session_cache: request_encoder.dashscope_caching_enabled(),
            state,
        })
    }

    fn prepare_full_base(
        previous: Option<&Self>,
        frame: &Frame,
        all_items: &[&CanonicalInputItem],
        instructions: String,
    ) -> Result<(Self, usize), ResponsesFrameRequestFault> {
        let Some(previous) = previous else {
            return Ok((
                Self {
                    revision: frame.revision(),
                    wire_input: Vec::new(),
                    instructions,
                    accepted_prefix: CanonicalPrefixProof::empty(),
                    wire_coverage: CanonicalPrefixProof::empty(),
                    compaction_instructions: None,
                    pending_calls: BTreeMap::new(),
                    last_output_index: None,
                    ark_cache: None,
                    temporary_parent: None,
                },
                0,
            ));
        };

        if previous.compaction_instructions.is_some_and(|proof| {
            proof != CompactionInstructionsProof::for_normalized_instructions(&instructions)
        }) {
            return Err(ResponsesFrameRequestFault::CompactionInstructionsMismatch);
        }

        let covered = previous.wire_coverage.item_count;
        if covered > all_items.len() {
            return Err(ResponsesFrameRequestFault::CoverageMismatch);
        }
        let observed =
            CanonicalPrefixProof::empty().extend(all_items[..covered].iter().copied())?;
        if observed != previous.wire_coverage {
            return Err(ResponsesFrameRequestFault::CoverageMismatch);
        }
        Ok((
            Self {
                revision: frame.revision(),
                wire_input: previous.wire_input.clone(),
                instructions,
                accepted_prefix: CanonicalPrefixProof::empty(),
                wire_coverage: previous.wire_coverage,
                compaction_instructions: previous.compaction_instructions,
                pending_calls: previous.pending_calls.clone(),
                last_output_index: None,
                ark_cache: None,
                temporary_parent: previous.temporary_parent.clone(),
            },
            covered,
        ))
    }

    fn prepare_delta_base(
        previous: Option<&Self>,
        frame: &Frame,
        base: FrameRevision,
        all_items: &[&CanonicalInputItem],
    ) -> Result<(Self, usize), ResponsesFrameRequestFault> {
        let previous = previous.ok_or(ResponsesFrameRequestFault::MissingDeltaBaseline)?;
        if previous.revision != base {
            return Err(ResponsesFrameRequestFault::DeltaBaselineMismatch);
        }
        let pending = previous
            .wire_coverage
            .item_count
            .checked_sub(previous.accepted_prefix.item_count)
            .ok_or(ResponsesFrameRequestFault::CoverageMismatch)?;
        if pending > all_items.len() {
            return Err(ResponsesFrameRequestFault::CoverageMismatch);
        }
        let observed = previous
            .accepted_prefix
            .extend(all_items[..pending].iter().copied())?;
        if observed != previous.wire_coverage {
            return Err(ResponsesFrameRequestFault::CoverageMismatch);
        }

        Ok((
            Self {
                revision: frame.revision(),
                wire_input: previous.wire_input.clone(),
                instructions: previous.instructions.clone(),
                accepted_prefix: previous.accepted_prefix,
                wire_coverage: previous.wire_coverage,
                compaction_instructions: previous.compaction_instructions,
                pending_calls: previous.pending_calls.clone(),
                last_output_index: None,
                ark_cache: None,
                temporary_parent: previous.temporary_parent.clone(),
            },
            pending,
        ))
    }

    fn lower_and_append(
        &mut self,
        item: &CanonicalInputItem,
        encoder: &CodexHttpV1Encoder,
    ) -> Result<(), ResponsesFrameRequestFault> {
        if is_system(item) {
            return Err(ResponsesFrameRequestFault::UnexpectedSystemItem);
        }
        let (_, values) = encoder
            .lower_canonical_item(item)
            .map_err(ResponsesFrameRequestFault::Encoding)?
            .into_parts();
        self.wire_input.extend(values);
        if let CanonicalInputItem::ToolResult { call_id, .. } = item {
            self.pending_calls
                .retain(|_, call| call.call_id != *call_id);
        }
        Ok(())
    }

    /// Records one public output after the release barrier admits its index.
    pub(super) fn append_public_output(
        &mut self,
        output_index: u64,
        canonical_item: &CanonicalInputItem,
        wire_item: Value,
    ) -> Result<(), ResponsesFrameRequestFault> {
        self.advance_output_index(output_index)?;
        self.wire_coverage = self.wire_coverage.extended(canonical_item)?;
        if let CanonicalInputItem::ToolCall { call_id, .. } = canonical_item {
            self.pending_calls.insert(
                output_index,
                PendingWireCall {
                    call_id: call_id.clone(),
                    wire_item: wire_item.clone(),
                },
            );
        }
        self.wire_input.push(wire_item);
        Ok(())
    }

    /// Records one provider-private output after the release barrier admits it.
    pub(super) fn append_private_output(
        &mut self,
        output_index: u64,
        kind: PrivateOutputKind,
        wire_item: Value,
    ) -> Result<(), ResponsesFrameRequestFault> {
        self.advance_output_index(output_index)?;
        match kind {
            PrivateOutputKind::Reasoning => self.wire_input.push(wire_item),
            PrivateOutputKind::Compaction => {
                self.ark_cache = None;
                let mut compacted = Vec::with_capacity(1 + self.pending_calls.len());
                compacted.push(wire_item);
                compacted.extend(
                    self.pending_calls
                        .values()
                        .map(|call| call.wire_item.clone()),
                );
                self.wire_input = compacted;
                self.compaction_instructions = Some(
                    CompactionInstructionsProof::for_normalized_instructions(&self.instructions),
                );
            }
        }
        Ok(())
    }

    fn advance_output_index(
        &mut self,
        output_index: u64,
    ) -> Result<(), ResponsesFrameRequestFault> {
        if self
            .last_output_index
            .is_some_and(|previous| output_index <= previous)
        {
            return Err(ResponsesFrameRequestFault::OutputOrder);
        }
        self.last_output_index = Some(output_index);
        Ok(())
    }

    pub(super) const fn revision(&self) -> FrameRevision {
        self.revision
    }

    /// Called only after the terminal envelope, output ledger, and usage have
    /// all passed validation. A failed or interrupted response never installs
    /// a remote cursor or local checkpoint, even when response.created supplied
    /// an ID. Unstored responses seal only the retained, non-ephemeral window.
    pub(super) fn record_cached_response(&mut self, id: &str, expire_at: Option<u64>) {
        if let Some(cache) = self.ark_cache.as_mut() {
            if cache.store_current_response {
                cache.response = ArkWirePrefixProof::for_items(&self.wire_input)
                    .map(|covered_wire| ArkCachedResponse {
                        id: id.to_owned(),
                        expire_at,
                        covered_wire,
                    });
            } else if cache.response.is_none() {
                cache.local_checkpoint = ArkWirePrefixProof::for_items(&self.wire_input);
            }
        }
    }

    #[cfg(test)]
    pub(super) const fn accepted_prefix(&self) -> CanonicalPrefixProof {
        self.accepted_prefix
    }

    #[cfg(test)]
    pub(super) const fn wire_coverage(&self) -> CanonicalPrefixProof {
        self.wire_coverage
    }

    #[cfg(test)]
    fn wire_input(&self) -> &[Value] {
        &self.wire_input
    }
}

#[derive(Debug)]
pub(super) struct PreparedResponsesFrameRequest {
    pub(super) request_body: Vec<u8>,
    pub(super) context_bytes: usize,
    pub(super) cache_continuation: bool,
    pub(super) dashscope_session_cache: bool,
    pub(super) state: ResponsesFrameRequestState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrivateOutputKind {
    Reasoning,
    Compaction,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ResponsesFrameRequestFault {
    #[error("temporary Responses parent is unavailable or incompatible")]
    TemporaryCheckpointUnavailable,
    #[error("Responses requires a model context window")]
    MissingContextWindow,
    #[error("Delta Frame has no accepted Responses wire baseline")]
    MissingDeltaBaseline,
    #[error("Delta Frame base does not match the Responses wire baseline")]
    DeltaBaselineMismatch,
    #[error("Responses canonical prefix coverage does not match the Frame")]
    CoverageMismatch,
    #[error("Responses private compaction was sealed under different System instructions")]
    CompactionInstructionsMismatch,
    #[error("System input appeared outside the Full Component snapshot")]
    UnexpectedSystemItem,
    #[error("Full Component snapshot contains more than one System item")]
    MultipleSystemItems,
    #[error("Responses output release order regressed")]
    OutputOrder,
    #[error("Responses canonical prefix proof could not be encoded")]
    Canonicalization,
    #[error(transparent)]
    Encoding(#[from] CodexHttpV1Error),
}

impl ResponsesFrameRequestFault {
    pub(super) fn failure_class(&self) -> OpenAiFailureClass {
        match self {
            Self::Encoding(CodexHttpV1Error::SerializedRequestBodyLimit) => {
                OpenAiFailureClass::RequestBodyLimit
            }
            Self::MissingContextWindow
            | Self::TemporaryCheckpointUnavailable
            | Self::MissingDeltaBaseline
            | Self::DeltaBaselineMismatch
            | Self::CoverageMismatch
            | Self::CompactionInstructionsMismatch
            | Self::UnexpectedSystemItem
            | Self::MultipleSystemItems
            | Self::OutputOrder
            | Self::Canonicalization
            | Self::Encoding(_) => OpenAiFailureClass::RequestPreparation,
        }
    }
}

fn ordered_frame_items(frame: &Frame) -> Vec<&CanonicalInputItem> {
    frame
        .submission()
        .replay()
        .iter()
        .chain(frame.submission().staged_inputs())
        .chain(frame.submission().projection().items())
        .filter(|item| !is_system(item))
        .collect()
}

fn frame_system_instructions(
    frame: &Frame,
    encoder: &CodexHttpV1Encoder,
) -> Result<String, ResponsesFrameRequestFault> {
    if frame
        .submission()
        .replay()
        .iter()
        .chain(frame.submission().staged_inputs())
        .any(is_system)
    {
        return Err(ResponsesFrameRequestFault::UnexpectedSystemItem);
    }
    let systems = frame
        .submission()
        .projection()
        .items()
        .iter()
        .filter(|item| is_system(item))
        .collect::<Vec<_>>();
    match frame.basis() {
        FrameBasis::DeltaFrom(_) if !systems.is_empty() => {
            Err(ResponsesFrameRequestFault::UnexpectedSystemItem)
        }
        FrameBasis::DeltaFrom(_) => Ok(String::new()),
        FrameBasis::Full if systems.len() > 1 => {
            Err(ResponsesFrameRequestFault::MultipleSystemItems)
        }
        FrameBasis::Full => systems.first().map_or(Ok(String::new()), |item| {
            encoder
                .lower_canonical_item(item)
                .map_err(ResponsesFrameRequestFault::Encoding)
                .and_then(|lowered| {
                    let (instructions, input) = lowered.into_parts();
                    if !input.is_empty() {
                        return Err(ResponsesFrameRequestFault::UnexpectedSystemItem);
                    }
                    instructions.ok_or(ResponsesFrameRequestFault::UnexpectedSystemItem)
                })
        }),
    }
}

fn is_system(item: &CanonicalInputItem) -> bool {
    matches!(
        item,
        CanonicalInputItem::Instruction {
            authority: InstructionAuthority::System,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU128, NonZeroU64};

    use serde_json::{json, Value};

    use crate::{
        component::execution::reaction::{
            ContextWindow, Frame, FrameBasis, FrameCapabilities, FrameConstraints, FrameProfile,
            FrameRevision, FrameSubmission, ProjectionSubmission, TargetContinuity, TargetEpoch,
            TargetIdentity, ToolCatalog,
        },
        component::execution::ToolDefinition,
        pom::Document,
        pom_resolution::resolve_system_document,
        provider::codex_http_v1::{
            CodexFunctionTool, CodexHttpV1Encoder, CodexHttpV1Error, CodexHttpV1Options,
        },
        transcript::{
            AssistantPhase, CanonicalInputItem, ConversationRole, InstructionAuthority,
            ASSISTANT_OUTPUT_INTERRUPTED_MARKER,
        },
    };

    use super::{PrivateOutputKind, ResponsesFrameRequestFault, ResponsesFrameRequestState};

    fn encoder() -> CodexHttpV1Encoder {
        CodexHttpV1Encoder::new(
            CodexHttpV1Options::new(
                crate::provider::ModelSpec::new("test-model", 272_000).unwrap(),
                None,
                None,
                None::<String>,
            )
            .unwrap(),
        )
    }

    fn ark_encoder() -> CodexHttpV1Encoder {
        CodexHttpV1Encoder::new(
            CodexHttpV1Options::new(
                crate::provider::ModelSpec::new("ark-test-model", 272_000).unwrap(),
                None,
                None,
                None::<String>,
            )
            .unwrap()
            .with_ark_caching(true),
        )
    }

    fn encoder_with_configured_tool() -> CodexHttpV1Encoder {
        CodexHttpV1Encoder::new(
            CodexHttpV1Options::new(
                crate::provider::ModelSpec::new("test-model", 272_000).unwrap(),
                Some(vec![CodexFunctionTool::new(
                    "configured_only",
                    "must not leak into a Frame request",
                    json!({}),
                    false,
                )
                .unwrap()]),
                None,
                None::<String>,
            )
            .unwrap(),
        )
    }

    fn target() -> TargetIdentity {
        TargetIdentity::new(NonZeroU128::new(73).unwrap())
    }

    fn epoch() -> TargetEpoch {
        TargetEpoch::new(NonZeroU64::MIN)
    }

    fn profile() -> FrameProfile {
        FrameProfile::new(
            FrameConstraints {
                max_frame_bytes: 64 * 1024,
                max_component_bytes: 16 * 1024,
                context_window: ContextWindow::Tokens(NonZeroU64::new(272_000).unwrap()),
                reserved_output_tokens: None,
            },
            FrameCapabilities::new(true),
        )
    }

    fn revision(sequence: u64) -> FrameRevision {
        FrameRevision::new(
            NonZeroU128::new(91).unwrap(),
            target(),
            epoch(),
            NonZeroU64::new(sequence).unwrap(),
        )
    }

    fn frame(
        revision: FrameRevision,
        prepared_against: TargetContinuity,
        basis: FrameBasis,
        replay: Vec<CanonicalInputItem>,
        staged_inputs: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
        tools: Vec<&str>,
    ) -> Frame {
        let submission = FrameSubmission::from_compiled(
            replay,
            staged_inputs,
            ProjectionSubmission::new(projection),
            ToolCatalog::new(tools.into_iter().map(str::to_owned).collect()).unwrap(),
            Vec::new(),
        );
        Frame::from_compiled(
            revision,
            target(),
            epoch(),
            prepared_against,
            profile(),
            basis,
            submission,
        )
        .unwrap()
    }

    fn frame_with_tool_definitions(
        revision: FrameRevision,
        prepared_against: TargetContinuity,
        basis: FrameBasis,
        replay: Vec<CanonicalInputItem>,
        staged_inputs: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
        tools: Vec<ToolDefinition>,
    ) -> Frame {
        let submission = FrameSubmission::from_compiled(
            replay,
            staged_inputs,
            ProjectionSubmission::new(projection),
            ToolCatalog::from_definitions(tools).unwrap(),
            Vec::new(),
        );
        Frame::from_compiled(
            revision,
            target(),
            epoch(),
            prepared_against,
            profile(),
            basis,
            submission,
        )
        .unwrap()
    }

    fn full(
        sequence: u64,
        replay: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
        tools: Vec<&str>,
    ) -> Frame {
        frame(
            revision(sequence),
            TargetContinuity::FullRequired { epoch: epoch() },
            FrameBasis::Full,
            replay,
            Vec::new(),
            projection,
            tools,
        )
    }

    fn delta(
        sequence: u64,
        base: FrameRevision,
        replay: Vec<CanonicalInputItem>,
        staged_inputs: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
    ) -> Frame {
        frame(
            revision(sequence),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: base,
            },
            FrameBasis::DeltaFrom(base),
            replay,
            staged_inputs,
            projection,
            Vec::new(),
        )
    }

    fn frame_with_ephemeral(
        sequence: u64,
        base: Option<FrameRevision>,
        replay: Vec<CanonicalInputItem>,
        staged_inputs: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
        ephemeral: Vec<CanonicalInputItem>,
    ) -> Frame {
        frame_with_ephemeral_and_tools(
            sequence,
            base,
            replay,
            staged_inputs,
            projection,
            ephemeral,
            Vec::new(),
        )
    }

    fn frame_with_ephemeral_and_tools(
        sequence: u64,
        base: Option<FrameRevision>,
        replay: Vec<CanonicalInputItem>,
        staged_inputs: Vec<CanonicalInputItem>,
        projection: Vec<CanonicalInputItem>,
        ephemeral: Vec<CanonicalInputItem>,
        tools: Vec<ToolDefinition>,
    ) -> Frame {
        let submission = FrameSubmission::from_compiled(
            replay,
            staged_inputs,
            ProjectionSubmission::new(projection),
            ToolCatalog::from_definitions(tools).unwrap(),
            Vec::new(),
        )
        .with_ephemeral(ephemeral);
        let (continuity, basis) = match base {
            Some(base) => (
                TargetContinuity::Accepted {
                    epoch: epoch(),
                    revision: base,
                },
                FrameBasis::DeltaFrom(base),
            ),
            None => (
                TargetContinuity::FullRequired { epoch: epoch() },
                FrameBasis::Full,
            ),
        };
        Frame::from_compiled(
            revision(sequence),
            target(),
            epoch(),
            continuity,
            profile(),
            basis,
            submission,
        )
        .unwrap()
    }

    fn ephemeral_user(text: &str) -> CanonicalInputItem {
        CanonicalInputItem::message(
            ConversationRole::User,
            resolve_system_document(Document::from_raw_text(text)),
        )
    }

    fn ephemeral_developer(text: &str) -> CanonicalInputItem {
        CanonicalInputItem::instruction(
            InstructionAuthority::Developer,
            resolve_system_document(Document::from_raw_text(text)),
        )
    }

    fn system(text: &str) -> CanonicalInputItem {
        CanonicalInputItem::instruction(
            InstructionAuthority::System,
            resolve_system_document(Document::from_raw_text(text)),
        )
    }

    fn body(request: &[u8]) -> Value {
        serde_json::from_slice(request).unwrap()
    }

    fn input(request: &[u8]) -> Vec<Value> {
        body(request)["input"].as_array().unwrap().clone()
    }

    fn tool_names(request: &[u8]) -> Vec<String> {
        body(request)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn initial_full_uses_snapshot_system_and_exact_tool_catalog() {
        let authored = CanonicalInputItem::assistant_text("authored", None);
        let frame = full(
            1,
            Vec::new(),
            vec![system("policy"), authored],
            vec!["lookup", "search"],
        );

        let prepared =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), 64 * 1024).unwrap();
        let body = body(&prepared.request_body);

        assert_eq!(body["instructions"], "policy");
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][0]["content"][0]["text"], "authored");
        assert_eq!(body["tools"][0]["name"], "lookup");
        assert_eq!(body["tools"][1]["name"], "search");
        assert_eq!(prepared.state.accepted_prefix().item_count(), 1);
        assert_eq!(
            prepared.state.accepted_prefix(),
            prepared.state.wire_coverage()
        );
    }

    #[test]
    fn lowers_typed_sections_in_replay_staged_projection_order() {
        let replay = vec![CanonicalInputItem::assistant_text("replay", None)];
        let staged = vec![CanonicalInputItem::tool_result("call-1", "staged").unwrap()];
        let projection = vec![CanonicalInputItem::assistant_text("projection", None)];
        let frame = frame(
            revision(1),
            TargetContinuity::FullRequired { epoch: epoch() },
            FrameBasis::Full,
            replay,
            staged,
            projection,
            Vec::new(),
        );

        let prepared =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), 64 * 1024).unwrap();
        let input = input(&prepared.request_body);

        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["content"][0]["text"], "replay");
        assert_eq!(input[1]["type"], "function_call_output");
        assert_eq!(input[1]["output"], "staged");
        assert_eq!(input[2]["content"][0]["text"], "projection");
    }

    #[test]
    fn delta_reuses_ordered_private_and_public_outputs_without_resubmitting_public_item() {
        let initial = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("authored", None)],
            Vec::new(),
        );
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        state
            .append_private_output(
                0,
                PrivateOutputKind::Reasoning,
                json!({"type": "reasoning", "encrypted_content": "opaque"}),
            )
            .unwrap();
        let answer = CanonicalInputItem::assistant_text("answer", None);
        state
            .append_public_output(
                1,
                &answer,
                json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer"}]
                }),
            )
            .unwrap();

        let next = delta(
            2,
            revision(1),
            vec![answer],
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("next", None)],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&state), &next, &encoder(), 64 * 1024)
                .unwrap();
        let input = body(&prepared.request_body)["input"]
            .as_array()
            .unwrap()
            .clone();

        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["content"][0]["text"], "authored");
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[2]["content"][0]["text"], "answer");
        assert_eq!(input[3]["content"][0]["text"], "next");
        assert_eq!(prepared.state.accepted_prefix().item_count(), 3);
    }

    #[test]
    fn ephemeral_prompts_repeat_last_without_retaining_old_values_or_losing_tool_history() {
        let authored = CanonicalInputItem::assistant_text("authored", None);
        let initial = frame_with_ephemeral(
            1,
            None,
            Vec::new(),
            Vec::new(),
            vec![system("policy"), authored.clone()],
            vec![
                ephemeral_developer("current policy"),
                ephemeral_user("temporary A"),
            ],
        );
        let first =
            ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024).unwrap();
        let first_input = input(&first.request_body);
        assert_eq!(first_input.len(), 3);
        assert_eq!(first_input[0]["content"][0]["text"], "authored");
        assert_eq!(first_input[1]["role"], "developer");
        assert_eq!(first_input[1]["content"][0]["text"], "current policy");
        assert_eq!(first_input[2]["role"], "user");
        assert_eq!(first_input[2]["content"][0]["text"], "temporary A");
        assert_eq!(first.state.wire_input(), &first_input[..1]);
        assert_eq!(first.state.accepted_prefix().item_count(), 1);

        let mut state = first.state;
        let reasoning = json!({"type":"reasoning", "encrypted_content":"opaque"});
        state
            .append_private_output(0, PrivateOutputKind::Reasoning, reasoning.clone())
            .unwrap();
        let call = CanonicalInputItem::tool_call("call-1", "lookup", "{}").unwrap();
        let call_wire = json!({
            "type":"function_call", "call_id":"call-1", "name":"lookup", "arguments":"{}"
        });
        state
            .append_public_output(1, &call, call_wire.clone())
            .unwrap();
        let result = CanonicalInputItem::tool_result("call-1", "found").unwrap();
        let updated = CanonicalInputItem::assistant_text("updated", None);
        let second = frame_with_ephemeral(
            2,
            Some(revision(1)),
            vec![call.clone()],
            vec![result.clone()],
            vec![updated.clone()],
            vec![
                ephemeral_developer("current policy"),
                ephemeral_user("temporary A"),
            ],
        );
        let second =
            ResponsesFrameRequestState::prepare(Some(&state), &second, &encoder(), 64 * 1024)
                .unwrap();
        let second_input = input(&second.request_body);
        assert_eq!(second_input.len(), 7);
        assert_eq!(second_input[0], first_input[0]);
        assert_eq!(second_input[1], reasoning);
        assert_eq!(second_input[2], call_wire);
        assert_eq!(second_input[3]["type"], "function_call_output");
        assert_eq!(second_input[3]["call_id"], "call-1");
        assert_eq!(second_input[3]["output"], "found");
        assert_eq!(second_input[4]["content"][0]["text"], "updated");
        assert_eq!(&second_input[5..], &first_input[1..]);
        assert_eq!(second.state.wire_input(), &second_input[..5]);
        assert_eq!(second.state.accepted_prefix().item_count(), 4);
        assert_eq!(second.state.accepted_prefix(), second.state.wire_coverage());

        let changed = frame_with_ephemeral(
            3,
            Some(revision(2)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![ephemeral_user("temporary B")],
        );
        let changed = ResponsesFrameRequestState::prepare(
            Some(&second.state),
            &changed,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        let changed_input = input(&changed.request_body);
        assert_eq!(&changed_input[..5], &second_input[..5]);
        assert_eq!(changed_input.len(), 6);
        assert_eq!(changed_input[5]["content"][0]["text"], "temporary B");
        assert_eq!(
            changed.state.accepted_prefix(),
            second.state.accepted_prefix()
        );

        // A Full recovery also proves only retained input, irrespective of the
        // transient values used for the earlier requests.
        let recovered = frame_with_ephemeral(
            4,
            None,
            vec![authored, call, result, updated],
            Vec::new(),
            vec![system("policy")],
            vec![ephemeral_user("temporary B")],
        );
        let recovered = ResponsesFrameRequestState::prepare(
            Some(&changed.state),
            &recovered,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(input(&recovered.request_body), changed_input);
        let removed = delta(5, revision(4), Vec::new(), Vec::new(), Vec::new());
        let removed = ResponsesFrameRequestState::prepare(
            Some(&recovered.state),
            &removed,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(input(&removed.request_body), second_input[..5]);
    }

    #[test]
    fn ephemeral_prompts_are_excluded_from_parallel_compaction_sources_and_candidates() {
        let initial = frame_with_ephemeral(
            1,
            None,
            Vec::new(),
            Vec::new(),
            vec![
                system("policy"),
                CanonicalInputItem::assistant_text("old context", None),
                CanonicalInputItem::assistant_text("tail", None),
            ],
            vec![ephemeral_user("request-only-secret")],
        );
        let first =
            ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024).unwrap();
        let first_input = input(&first.request_body);
        let source = first.state.compaction_source().unwrap();
        assert_eq!(source.input, first_input[..1]);
        assert_eq!(source.instructions, "policy");

        let next = frame_with_ephemeral(
            2,
            Some(revision(1)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![ephemeral_user("request-only-secret")],
        );
        let summary = json!({"type":"message", "role":"assistant", "content":"Summary"});
        let compacted = first
            .state
            .with_parallel_compaction(&source, std::slice::from_ref(&summary), &next, &encoder())
            .unwrap()
            .unwrap();
        let next =
            ResponsesFrameRequestState::prepare(Some(&compacted), &next, &encoder(), 64 * 1024)
                .unwrap();
        assert_eq!(
            input(&next.request_body),
            vec![
                summary.clone(),
                first_input[1].clone(),
                first_input[2].clone(),
            ]
        );
        assert_eq!(
            next.state.wire_input(),
            &[summary.clone(), first_input[1].clone()]
        );
        assert_eq!(next.state.compaction_source().unwrap().input, vec![summary]);
        assert_eq!(next.state.accepted_prefix(), first.state.accepted_prefix());
        assert_eq!(next.state.wire_coverage(), first.state.wire_coverage());
    }

    #[test]
    fn compaction_keeps_pending_call_and_delta_appends_its_output() {
        let initial = full(1, Vec::new(), Vec::new(), Vec::new());
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let call = CanonicalInputItem::tool_call("call-1", "lookup", "{}").unwrap();
        state
            .append_public_output(
                0,
                &call,
                json!({
                    "type": "function_call",
                    "call_id": "call-1",
                    "name": "lookup",
                    "arguments": "{}"
                }),
            )
            .unwrap();
        state
            .append_private_output(
                1,
                PrivateOutputKind::Compaction,
                json!({
                    "type": "compaction",
                    "id": "cmp-1",
                    "encrypted_content": "opaque"
                }),
            )
            .unwrap();
        assert_eq!(state.wire_input().len(), 2);
        assert_eq!(state.wire_input()[0]["type"], "compaction");
        assert_eq!(state.wire_input()[1]["call_id"], "call-1");

        let result = CanonicalInputItem::tool_result("call-1", "done").unwrap();
        let next = delta(2, revision(1), vec![call], vec![result], Vec::new());
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&state), &next, &encoder(), 64 * 1024)
                .unwrap();
        let input = body(&prepared.request_body)["input"]
            .as_array()
            .unwrap()
            .clone();

        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], "compaction");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["output"], "done");
    }

    #[test]
    fn full_recovery_requires_exact_versioned_prefix_coverage() {
        let initial = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("first", None)],
            Vec::new(),
        );
        let state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let mismatched = full(
            2,
            vec![CanonicalInputItem::assistant_text("different", None)],
            Vec::new(),
            Vec::new(),
        );

        let error =
            ResponsesFrameRequestState::prepare(Some(&state), &mismatched, &encoder(), 64 * 1024)
                .unwrap_err();
        assert!(matches!(
            error,
            ResponsesFrameRequestFault::CoverageMismatch
        ));
    }

    #[test]
    fn full_recovers_from_private_compaction_with_matching_canonical_coverage() {
        let authored = CanonicalInputItem::assistant_text("authored", None);
        let initial = full(1, Vec::new(), vec![authored.clone()], Vec::new());
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let provider_output = CanonicalInputItem::assistant_text("provider", None);
        state
            .append_public_output(
                0,
                &provider_output,
                json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "provider"}]
                }),
            )
            .unwrap();
        state
            .append_private_output(
                1,
                PrivateOutputKind::Compaction,
                json!({
                    "type": "compaction",
                    "id": "cmp-1",
                    "encrypted_content": "opaque"
                }),
            )
            .unwrap();

        let next = full(
            2,
            vec![authored, provider_output],
            vec![CanonicalInputItem::assistant_text("after", None)],
            Vec::new(),
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&state), &next, &encoder(), 64 * 1024)
                .unwrap();
        let input = input(&prepared.request_body);

        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["type"], "compaction");
        assert_eq!(input[1]["content"][0]["text"], "after");
        assert_eq!(prepared.state.accepted_prefix().item_count(), 3);
        assert_eq!(
            prepared.state.accepted_prefix(),
            prepared.state.wire_coverage()
        );
    }

    #[test]
    fn compacted_full_recovery_requires_the_same_system_snapshot() {
        let authored = CanonicalInputItem::assistant_text("authored", None);
        let initial = full(
            1,
            Vec::new(),
            vec![system("stable"), authored.clone()],
            Vec::new(),
        );
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        state
            .append_private_output(
                0,
                PrivateOutputKind::Compaction,
                json!({
                    "type": "compaction",
                    "id": "cmp-system",
                    "encrypted_content": "opaque"
                }),
            )
            .unwrap();
        assert!(state.compaction_instructions.is_some());

        let same = full(
            2,
            vec![authored.clone()],
            vec![system("stable")],
            Vec::new(),
        );
        let recovered =
            ResponsesFrameRequestState::prepare(Some(&state), &same, &encoder(), 64 * 1024)
                .unwrap();
        assert_eq!(body(&recovered.request_body)["instructions"], "stable");
        assert_eq!(input(&recovered.request_body)[0]["type"], "compaction");

        let changed = full(
            2,
            vec![authored.clone()],
            vec![system("changed")],
            Vec::new(),
        );
        assert!(matches!(
            ResponsesFrameRequestState::prepare(Some(&state), &changed, &encoder(), 64 * 1024),
            Err(ResponsesFrameRequestFault::CompactionInstructionsMismatch)
        ));

        let cleared = full(2, vec![authored], Vec::new(), Vec::new());
        assert!(matches!(
            ResponsesFrameRequestState::prepare(Some(&state), &cleared, &encoder(), 64 * 1024),
            Err(ResponsesFrameRequestFault::CompactionInstructionsMismatch)
        ));
    }

    #[test]
    fn full_recovery_rejects_coverage_count_larger_than_candidate() {
        let initial = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("covered", None)],
            Vec::new(),
        );
        let state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let shorter = full(2, Vec::new(), Vec::new(), Vec::new());

        let error =
            ResponsesFrameRequestState::prepare(Some(&state), &shorter, &encoder(), 64 * 1024)
                .unwrap_err();

        assert!(matches!(
            error,
            ResponsesFrameRequestFault::CoverageMismatch
        ));
    }

    #[test]
    fn delta_requires_an_exact_accepted_revision_baseline() {
        let exact_base = revision(1);
        let without_baseline = delta(2, exact_base, Vec::new(), Vec::new(), Vec::new());
        assert!(matches!(
            ResponsesFrameRequestState::prepare(None, &without_baseline, &encoder(), 64 * 1024),
            Err(ResponsesFrameRequestFault::MissingDeltaBaseline)
        ));

        let initial = full(1, Vec::new(), Vec::new(), Vec::new());
        let state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let wrong_base = revision(7);
        let mismatched = delta(8, wrong_base, Vec::new(), Vec::new(), Vec::new());
        assert!(matches!(
            ResponsesFrameRequestState::prepare(Some(&state), &mismatched, &encoder(), 64 * 1024),
            Err(ResponsesFrameRequestFault::DeltaBaselineMismatch)
        ));

        let exact = delta(
            2,
            exact_base,
            Vec::new(),
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("delta", None)],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&state), &exact, &encoder(), 64 * 1024)
                .unwrap();
        assert_eq!(prepared.state.revision(), revision(2));
        assert_eq!(
            input(&prepared.request_body)[0]["content"][0]["text"],
            "delta"
        );
    }

    #[test]
    fn without_compaction_delta_preserves_system_while_full_replaces_and_clears_it() {
        let authored = CanonicalInputItem::assistant_text("authored", None);
        let initial = full(
            1,
            Vec::new(),
            vec![system("old"), authored.clone()],
            Vec::new(),
        );
        let initial =
            ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024).unwrap();
        assert!(initial.state.compaction_instructions.is_none());
        assert_eq!(body(&initial.request_body)["instructions"], "old");

        let delta_item = CanonicalInputItem::assistant_text("delta", None);
        let unchanged = delta(
            2,
            revision(1),
            Vec::new(),
            Vec::new(),
            vec![delta_item.clone()],
        );
        let unchanged = ResponsesFrameRequestState::prepare(
            Some(&initial.state),
            &unchanged,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(body(&unchanged.request_body)["instructions"], "old");

        let replacement_item = CanonicalInputItem::assistant_text("replacement", None);
        let replaced = full(
            3,
            vec![authored.clone(), delta_item.clone()],
            vec![system("new"), replacement_item.clone()],
            Vec::new(),
        );
        let replaced = ResponsesFrameRequestState::prepare(
            Some(&unchanged.state),
            &replaced,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(body(&replaced.request_body)["instructions"], "new");

        let cleared = full(
            4,
            vec![authored, delta_item, replacement_item],
            Vec::new(),
            Vec::new(),
        );
        let cleared = ResponsesFrameRequestState::prepare(
            Some(&replaced.state),
            &cleared,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert!(body(&cleared.request_body).get("instructions").is_none());
    }

    #[test]
    fn every_frame_uses_its_exact_tool_snapshot_including_empty_and_changed() {
        let encoder = encoder_with_configured_tool();
        let initial = full(1, Vec::new(), Vec::new(), vec!["zeta", "alpha"]);
        let initial =
            ResponsesFrameRequestState::prepare(None, &initial, &encoder, 64 * 1024).unwrap();
        assert_eq!(tool_names(&initial.request_body), vec!["alpha", "zeta"]);
        let initial_body = body(&initial.request_body);
        assert_eq!(
            initial_body["tools"][0]["description"],
            "AgentView native tool"
        );
        assert_eq!(initial_body["tools"][0]["parameters"]["type"], "object");
        assert_eq!(
            initial_body["tools"][0]["parameters"]["additionalProperties"],
            true
        );
        assert_eq!(initial_body["tools"][0]["strict"], false);

        let empty = delta(2, revision(1), Vec::new(), Vec::new(), Vec::new());
        let empty =
            ResponsesFrameRequestState::prepare(Some(&initial.state), &empty, &encoder, 64 * 1024)
                .unwrap();
        assert!(tool_names(&empty.request_body).is_empty());

        let changed = frame(
            revision(3),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(2),
            },
            FrameBasis::DeltaFrom(revision(2)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["beta"],
        );
        let changed =
            ResponsesFrameRequestState::prepare(Some(&empty.state), &changed, &encoder, 64 * 1024)
                .unwrap();
        assert_eq!(tool_names(&changed.request_body), vec!["beta"]);
    }

    #[test]
    fn full_and_delta_requests_encode_changed_tool_descriptions_and_schemas() {
        let initial_tool = ToolDefinition::new(
            "lookup",
            "Look up an account by id.",
            json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
            }),
        )
        .unwrap();
        let initial = frame_with_tool_definitions(
            revision(1),
            TargetContinuity::FullRequired { epoch: epoch() },
            FrameBasis::Full,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![initial_tool],
        );
        let initial =
            ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024).unwrap();
        let initial_body = body(&initial.request_body);
        assert_eq!(
            initial_body["tools"][0]["description"],
            "Look up an account by id."
        );
        assert_eq!(
            initial_body["tools"][0]["parameters"]["properties"]["id"]["type"],
            "string"
        );
        assert_eq!(initial_body["tools"][0]["strict"], false);

        let changed_tool = ToolDefinition::new(
            "lookup",
            "Look up an account by id and region.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "region": {"type": "string"},
                },
                "required": ["id", "region"],
                "additionalProperties": false,
            }),
        )
        .unwrap()
        .with_strict(true);
        let changed = frame_with_tool_definitions(
            revision(2),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(1),
            },
            FrameBasis::DeltaFrom(revision(1)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![changed_tool],
        );
        let changed = ResponsesFrameRequestState::prepare(
            Some(&initial.state),
            &changed,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        let changed_body = body(&changed.request_body);
        assert_eq!(
            changed_body["tools"][0]["description"],
            "Look up an account by id and region."
        );
        assert_eq!(
            changed_body["tools"][0]["parameters"]["properties"]["region"]["type"],
            "string"
        );
        assert_eq!(changed_body["tools"][0]["strict"], true);
    }

    #[test]
    fn interrupted_item_expands_without_disturbing_canonical_item_coverage() {
        let interrupted = CanonicalInputItem::interrupted_assistant_text(
            "partial",
            Some(AssistantPhase::Commentary),
        );
        let sealed = CanonicalInputItem::assistant_text("sealed", None);
        let frame = full(1, Vec::new(), vec![interrupted, sealed], Vec::new());

        let prepared =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), 64 * 1024).unwrap();
        let input = input(&prepared.request_body);

        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["role"], "assistant");
        assert_eq!(input[0]["phase"], "commentary");
        assert_eq!(input[0]["content"][0]["text"], "partial");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(
            input[1]["content"][0]["text"],
            ASSISTANT_OUTPUT_INTERRUPTED_MARKER
        );
        assert_eq!(input[2]["content"][0]["text"], "sealed");
        assert_eq!(prepared.state.accepted_prefix().item_count(), 2);
    }

    #[test]
    fn serialized_body_limit_is_inclusive_at_the_complete_frame_boundary() {
        let frame = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("bounded", None)],
            vec!["lookup"],
        );
        let unbounded =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), usize::MAX).unwrap();
        let exact_len = unbounded.request_body.len();

        let exact =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), exact_len).unwrap();
        assert_eq!(exact.request_body, unbounded.request_body);
        assert!(matches!(
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), exact_len - 1),
            Err(ResponsesFrameRequestFault::Encoding(
                CodexHttpV1Error::SerializedRequestBodyLimit
            ))
        ));
    }

    #[test]
    fn ephemeral_prompt_bytes_count_towards_the_serialized_request_limit() {
        let retained_only = full(1, Vec::new(), Vec::new(), Vec::new());
        let retained_limit =
            ResponsesFrameRequestState::prepare(None, &retained_only, &encoder(), usize::MAX)
                .unwrap()
                .request_body
                .len();
        let frame = frame_with_ephemeral(
            1,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![ephemeral_user("request-only prompt")],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), usize::MAX).unwrap();
        assert!(prepared.request_body.len() > retained_limit);
        assert!(prepared.state.wire_input().is_empty());
        assert_eq!(prepared.state.accepted_prefix().item_count(), 0);
        assert!(matches!(
            ResponsesFrameRequestState::prepare(None, &frame, &encoder(), retained_limit),
            Err(ResponsesFrameRequestFault::Encoding(
                CodexHttpV1Error::SerializedRequestBodyLimit
            ))
        ));
        assert!(ResponsesFrameRequestState::prepare(
            None,
            &frame,
            &encoder(),
            prepared.request_body.len(),
        )
        .is_ok());
    }

    #[test]
    fn context_estimates_and_output_reserves_do_not_reject_encodable_frames() {
        let make_frame = |window, reserve| {
            let mut profile = profile();
            profile.constraints.context_window =
                ContextWindow::Tokens(NonZeroU64::new(window).unwrap());
            profile.constraints.reserved_output_tokens = reserve;
            Frame::from_compiled(
                revision(1),
                target(),
                epoch(),
                TargetContinuity::FullRequired { epoch: epoch() },
                profile,
                FrameBasis::Full,
                FrameSubmission::from_compiled(
                    Vec::new(),
                    Vec::new(),
                    ProjectionSubmission::new(vec![CanonicalInputItem::assistant_text(
                        "bounded", None,
                    )]),
                    ToolCatalog::new(Vec::new()).unwrap(),
                    Vec::new(),
                )
                .with_ephemeral(vec![ephemeral_user("request-only context")]),
            )
            .unwrap()
        };
        let prepared = ResponsesFrameRequestState::prepare(
            None,
            &make_frame(272_000, None),
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        let tokens = prepared.request_body.len().div_ceil(4) as u64;
        assert!(ResponsesFrameRequestState::prepare(
            None,
            &make_frame(tokens + 64, Some(64)),
            &encoder(),
            64 * 1024,
        )
        .is_ok());
        assert!(
            ResponsesFrameRequestState::prepare(
                None,
                &make_frame(tokens + 63, Some(64)),
                &encoder(),
                64 * 1024,
            ).is_ok()
        );
        assert!(
            ResponsesFrameRequestState::prepare(
                None,
                &make_frame(u64::MAX, Some(u64::MAX - 1)),
                &encoder(),
                64 * 1024,
            ).is_ok()
        );
    }

    #[test]
    fn parallel_compaction_preserves_latest_tail_and_full_then_delta_coverage() {
        let old = CanonicalInputItem::assistant_text("old context ".repeat(100), None);
        let tail = CanonicalInputItem::assistant_text("tail", None);
        let initial = full(
            1,
            Vec::new(),
            vec![system("stable"), old.clone(), tail.clone()],
            Vec::new(),
        );
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let source = state.compaction_source().unwrap();
        assert_eq!(source.input, state.wire_input[..1]);

        let arriving = CanonicalInputItem::assistant_text("arrived during compaction", None);
        state.append_public_output(0, &arriving, json!({
            "type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"arrived during compaction"}],
        })).unwrap();
        let next_item = CanonicalInputItem::assistant_text("next", None);
        let next = delta(
            2,
            revision(1),
            vec![arriving.clone()],
            Vec::new(),
            vec![next_item.clone()],
        );
        let output = vec![
            json!({"type":"message", "role":"assistant", "content":"Summary of earlier context"}),
        ];
        let candidate = state
            .with_parallel_compaction(&source, &output, &next, &encoder())
            .unwrap()
            .unwrap();
        assert_eq!(candidate.accepted_prefix, state.accepted_prefix);
        assert_eq!(candidate.wire_coverage, state.wire_coverage);
        assert_eq!(
            &candidate.wire_input[output.len()..],
            &state.wire_input[source.input.len()..]
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&candidate), &next, &encoder(), 64 * 1024)
                .unwrap();
        let wire = input(&prepared.request_body);
        assert!(wire.starts_with(&output));
        assert_eq!(wire.len(), output.len() + 3);
        assert_eq!(prepared.state.accepted_prefix.item_count(), 4);
        assert_eq!(prepared.state.accepted_prefix, prepared.state.wire_coverage);

        let recovery = full(
            3,
            vec![old, tail, arriving, next_item],
            vec![system("stable")],
            Vec::new(),
        );
        let recovered = ResponsesFrameRequestState::prepare(
            Some(&prepared.state),
            &recovery,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(input(&recovered.request_body), wire);
        let subsequent = delta(
            4,
            revision(3),
            Vec::new(),
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("after recovery", None)],
        );
        let continued = ResponsesFrameRequestState::prepare(
            Some(&recovered.state),
            &subsequent,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert!(input(&continued.request_body).starts_with(&wire));
        assert_eq!(continued.state.wire_coverage.item_count(), 5);

        // A later compaction can cover the previous summary while preserving
        // the same canonical coverage and the now-newest tail.
        let second_source = continued.state.compaction_source().unwrap();
        let final_frame = delta(5, revision(4), Vec::new(), Vec::new(), Vec::new());
        let second_output =
            vec![json!({"type":"message", "role":"assistant", "content":"Updated summary"})];
        let second_base = continued
            .state
            .with_parallel_compaction(&second_source, &second_output, &final_frame, &encoder())
            .unwrap()
            .unwrap();
        let final_request = ResponsesFrameRequestState::prepare(
            Some(&second_base),
            &final_frame,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        assert_eq!(
            input(&final_request.request_body),
            vec![
                second_output[0].clone(),
                continued.state.wire_input.last().unwrap().clone()
            ]
        );
        assert_eq!(
            final_request.state.wire_coverage,
            continued.state.wire_coverage
        );
    }

    #[test]
    fn parallel_compaction_refuses_changed_system_or_replaced_prefix() {
        let items = vec![
            CanonicalInputItem::assistant_text("old", None),
            CanonicalInputItem::assistant_text("tail", None),
        ];
        let mut projection = vec![system("stable")];
        projection.extend(items.clone());
        let initial = full(1, Vec::new(), projection, Vec::new());
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let source = state.compaction_source().unwrap();
        let output = vec![json!({"type":"message", "role":"assistant", "content":"Summary"})];
        for next_system in [vec![system("changed")], Vec::new()] {
            let next = full(2, items.clone(), next_system, Vec::new());
            assert!(state
                .with_parallel_compaction(&source, &output, &next, &encoder())
                .unwrap()
                .is_none());
            // Discarding a candidate leaves the ordinary System replacement valid.
            assert!(ResponsesFrameRequestState::prepare(
                Some(&state),
                &next,
                &encoder(),
                64 * 1024
            )
            .is_ok());
        }
        let next = delta(2, revision(1), Vec::new(), Vec::new(), Vec::new());
        state.wire_input[0] =
            json!({"type":"message", "role":"assistant", "content":"Other lineage"});
        assert!(state
            .with_parallel_compaction(&source, &output, &next, &encoder())
            .unwrap()
            .is_none());
    }

    #[test]
    fn parallel_compaction_cuts_only_before_a_closed_tail() {
        let initial = full(1, Vec::new(), Vec::new(), Vec::new());
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let text = json!({"type":"message", "role":"user", "content":"past"});
        let call = json!({"type":"function_call", "call_id":"one", "name":"lookup", "arguments":"{}", "status":"completed"});
        let result = json!({"type":"function_call_output", "call_id":"one", "output":"done"});
        let reasoning = json!({"type":"reasoning", "encrypted_content":"opaque"});
        state.wire_input = vec![text.clone(), call.clone(), reasoning.clone()];
        assert_eq!(state.compaction_source().unwrap().input, vec![text.clone()]);
        state.wire_input = vec![
            text.clone(),
            call.clone(),
            result.clone(),
            reasoning.clone(),
        ];
        assert_eq!(
            state.compaction_source().unwrap().input,
            vec![text.clone(), call.clone(), result.clone()]
        );
        state.wire_input = vec![call, result];
        assert!(
            state.compaction_source().is_none(),
            "keeping the last item must not split a call/result pair"
        );
        state.wire_input = vec![
            text.clone(),
            json!({"type":"message", "status":"incomplete"}),
            reasoning,
        ];
        assert_eq!(state.compaction_source().unwrap().input, vec![text]);
    }

    #[test]
    fn staged_tool_output_is_appended_once_and_not_replayed_again() {
        let initial = full(1, Vec::new(), Vec::new(), vec!["lookup"]);
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let call = CanonicalInputItem::tool_call("call-1", "lookup", "{}").unwrap();
        state
            .append_public_output(
                0,
                &call,
                json!({
                    "type": "function_call",
                    "call_id": "call-1",
                    "name": "lookup",
                    "arguments": "{}"
                }),
            )
            .unwrap();
        let result = CanonicalInputItem::tool_result("call-1", "done").unwrap();
        let with_output = frame(
            revision(2),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(1),
            },
            FrameBasis::DeltaFrom(revision(1)),
            vec![call.clone()],
            vec![result.clone()],
            Vec::new(),
            vec!["lookup"],
        );
        let with_output =
            ResponsesFrameRequestState::prepare(Some(&state), &with_output, &encoder(), 64 * 1024)
                .unwrap();
        let first_input = input(&with_output.request_body);
        assert_eq!(
            first_input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .count(),
            1
        );
        assert!(with_output.state.pending_calls.is_empty());

        let no_new_output = delta(3, revision(2), Vec::new(), Vec::new(), Vec::new());
        let no_new_output = ResponsesFrameRequestState::prepare(
            Some(&with_output.state),
            &no_new_output,
            &encoder(),
            64 * 1024,
        )
        .unwrap();
        let second_input = input(&no_new_output.request_body);
        assert_eq!(
            second_input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .count(),
            1
        );
        assert_eq!(second_input, first_input);
    }

    #[test]
    fn delta_cannot_smuggle_a_system_replacement() {
        let initial = full(1, Vec::new(), vec![system("old")], Vec::new());
        let state = ResponsesFrameRequestState::prepare(None, &initial, &encoder(), 64 * 1024)
            .unwrap()
            .state;
        let malformed = delta(2, revision(1), Vec::new(), Vec::new(), vec![system("new")]);

        let error =
            ResponsesFrameRequestState::prepare(Some(&state), &malformed, &encoder(), 64 * 1024)
                .unwrap_err();
        assert!(matches!(
            error,
            ResponsesFrameRequestFault::UnexpectedSystemItem
        ));
    }

    #[test]
    fn temporary_ark_ephemeral_input_keeps_the_parent_and_is_never_replayed() {
        let encoder = ark_encoder();
        let retained = CanonicalInputItem::assistant_text("retained parent", None);
        let initial = full(
            1,
            Vec::new(),
            vec![system("policy"), retained.clone()],
            Vec::new(),
        );
        let mut initial = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        initial.record_cached_response("resp_parent", None);
        initial.make_temporary(&encoder).unwrap();
        let frame = frame_with_ephemeral(
            2,
            None,
            vec![retained],
            Vec::new(),
            vec![system("policy")],
            vec![ephemeral_user("one request only")],
        );
        let mut first =
            ResponsesFrameRequestState::prepare(Some(&initial), &frame, &encoder, usize::MAX)
                .unwrap();
        let request = body(&first.request_body);
        assert_eq!(request["previous_response_id"], "resp_parent");
        assert_eq!(request["store"], false);
        assert!(request.get("caching").is_none());
        assert_eq!(request["input"].as_array().unwrap().len(), 1);
        assert_eq!(first.state.wire_input, initial.wire_input);
        first
            .state
            .record_cached_response("resp_child_not_stored", None);
        let next = delta(3, revision(2), Vec::new(), Vec::new(), Vec::new());
        let next =
            ResponsesFrameRequestState::prepare(Some(&first.state), &next, &encoder, usize::MAX)
                .unwrap();
        let request = body(&next.request_body);
        assert_eq!(request["previous_response_id"], "resp_parent");
        assert_eq!(request["store"], false);
        assert!(request["input"].as_array().unwrap().is_empty());
        assert!(next.state.ark_cache.is_none());
    }

    #[test]
    fn temporary_ark_checkpoint_rejects_unsealed_expired_or_incompatible_parents() {
        let encoder = ark_encoder();
        let retained = CanonicalInputItem::assistant_text("retained parent", None);
        let initial = full(
            1,
            Vec::new(),
            vec![system("policy"), retained.clone()],
            Vec::new(),
        );
        let mut initial = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        assert!(matches!(
            initial.make_temporary(&encoder),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
        initial.record_cached_response("resp_expired", Some(0));
        assert!(matches!(
            initial.make_temporary(&encoder),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
        initial.record_cached_response("resp_parent", None);
        initial.make_temporary(&encoder).unwrap();
        let changed_system = full(
            2,
            vec![retained.clone()],
            vec![system("other policy")],
            Vec::new(),
        );
        assert!(matches!(
            ResponsesFrameRequestState::prepare(
                Some(&initial),
                &changed_system,
                &encoder,
                usize::MAX
            ),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
        let changed_tools = full(
            2,
            vec![retained.clone()],
            vec![system("policy")],
            vec!["new_tool"],
        );
        assert!(matches!(
            ResponsesFrameRequestState::prepare(
                Some(&initial),
                &changed_tools,
                &encoder,
                usize::MAX
            ),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
        let frame = full(2, vec![retained], vec![system("policy")], Vec::new());
        let super::TemporaryArkLineage::Remote(response) =
            &mut initial.temporary_parent.as_mut().unwrap().lineage
        else {
            panic!("stored parent must remain remote");
        };
        response.expire_at = Some(0);
        assert!(matches!(
            ResponsesFrameRequestState::prepare(Some(&initial), &frame, &encoder, usize::MAX),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
    }

    #[test]
    fn ark_delta_uses_only_the_suffix_and_never_inherits_an_unsealed_cursor() {
        let encoder = ark_encoder();
        let initial = full(
            1,
            Vec::new(),
            vec![
                system("policy"),
                CanonicalInputItem::assistant_text("retained", None),
            ],
            Vec::new(),
        );
        let mut initial = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        initial.record_cached_response("resp_first", None);
        let item = CanonicalInputItem::assistant_text("new item", None);
        let next = delta(2, revision(1), Vec::new(), Vec::new(), vec![item.clone()]);
        let next = ResponsesFrameRequestState::prepare(Some(&initial), &next, &encoder, usize::MAX)
            .unwrap();
        let request = body(&next.request_body);
        assert_eq!(request["previous_response_id"], "resp_first");
        assert_eq!(
            request["input"],
            json!(encoder.lower_canonical_item(&item).unwrap().into_parts().1)
        );
        assert!(request.get("instructions").is_none());
        assert!(request.get("tools").is_none());
        assert!(next.context_bytes > next.request_body.len());
        assert_eq!(next.state.wire_input.len(), 2);

        // Handoff installs the candidate, not the previous completed cursor.
        let third = delta(3, revision(2), Vec::new(), Vec::new(), Vec::new());
        let third =
            ResponsesFrameRequestState::prepare(Some(&next.state), &third, &encoder, usize::MAX)
                .unwrap();
        assert!(body(&third.request_body)
            .get("previous_response_id")
            .is_none());
    }

    #[test]
    fn ark_ephemeral_main_preserves_the_parent_and_all_durable_suffix_items() {
        let encoder = ark_encoder();
        let lower =
            |item: &CanonicalInputItem| encoder.lower_canonical_item(item).unwrap().into_parts().1;
        let retained = CanonicalInputItem::assistant_text("retained", None);
        let first = full(
            1,
            Vec::new(),
            vec![system("policy"), retained.clone()],
            Vec::new(),
        );
        let mut first = ResponsesFrameRequestState::prepare(None, &first, &encoder, usize::MAX)
            .unwrap()
            .state;
        first.record_cached_response("resp_first", None);
        let next_input = ephemeral_user("durable user input");
        let first_prompt = ephemeral_user("temporary A");
        let ephemeral = frame_with_ephemeral(
            2,
            Some(revision(1)),
            Vec::new(),
            Vec::new(),
            vec![next_input.clone()],
            vec![first_prompt.clone()],
        );
        let mut ephemeral =
            ResponsesFrameRequestState::prepare(Some(&first), &ephemeral, &encoder, usize::MAX)
                .unwrap();
        let request = body(&ephemeral.request_body);
        assert_eq!(request["store"], false);
        assert!(request.get("caching").is_none());
        assert_eq!(request["previous_response_id"], "resp_first");
        assert!(request.get("instructions").is_none());
        assert!(request.get("tools").is_none());
        assert_eq!(
            input(&ephemeral.request_body),
            [lower(&next_input), lower(&first_prompt)].concat()
        );
        assert_eq!(
            ephemeral.state.wire_input,
            [first.wire_input.clone(), lower(&next_input)].concat()
        );
        assert!(ephemeral.cache_continuation);

        let reasoning = json!({"type":"reasoning", "encrypted_content":"opaque"});
        ephemeral
            .state
            .append_private_output(0, PrivateOutputKind::Reasoning, reasoning.clone())
            .unwrap();
        let call = CanonicalInputItem::tool_call("call-ephemeral", "lookup", "{}").unwrap();
        let call_wire = lower(&call).remove(0);
        ephemeral
            .state
            .append_public_output(1, &call, call_wire.clone())
            .unwrap();
        ephemeral
            .state
            .record_cached_response("resp_ephemeral", None);
        let result = CanonicalInputItem::tool_result("call-ephemeral", "found").unwrap();
        let updated = CanonicalInputItem::assistant_text("updated state", None);
        let second_prompt = ephemeral_developer("temporary B");
        let repeated = frame_with_ephemeral(
            3,
            Some(revision(2)),
            vec![call.clone()],
            vec![result.clone()],
            vec![updated.clone()],
            vec![second_prompt.clone()],
        );
        let mut repeated = ResponsesFrameRequestState::prepare(
            Some(&ephemeral.state),
            &repeated,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        let mut durable_suffix = lower(&next_input);
        durable_suffix.extend([reasoning, call_wire]);
        durable_suffix.extend(lower(&result));
        durable_suffix.extend(lower(&updated));
        assert_eq!(
            input(&repeated.request_body),
            [durable_suffix.clone(), lower(&second_prompt)].concat()
        );
        let request = body(&repeated.request_body);
        assert_eq!(request["previous_response_id"], "resp_first");
        assert_eq!(request["store"], false);
        assert!(request.get("caching").is_none());
        assert!(repeated.state.pending_calls.is_empty());
        let answer = CanonicalInputItem::assistant_text("retained answer", None);
        let answer_wire = lower(&answer).remove(0);
        repeated
            .state
            .append_public_output(0, &answer, answer_wire.clone())
            .unwrap();
        repeated
            .state
            .record_cached_response("resp_repeated_not_stored", None);
        durable_suffix.push(answer_wire);

        // A Temporary fork after these completed Main turns must upload the
        // same durable suffix; its remote parent does not cover that suffix.
        let mut temporary = repeated.state.clone();
        temporary.make_temporary(&encoder).unwrap();
        let temporary_frame = full(
            4,
            vec![retained, next_input, call, result, updated, answer.clone()],
            vec![system("policy")],
            Vec::new(),
        );
        let temporary = ResponsesFrameRequestState::prepare(
            Some(&temporary),
            &temporary_frame,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(input(&temporary.request_body), durable_suffix);
        assert_eq!(
            body(&temporary.request_body)["previous_response_id"],
            "resp_first"
        );
        assert_eq!(body(&temporary.request_body)["store"], false);

        let durable_next = ephemeral_user("next user input");
        let next = delta(
            4,
            revision(3),
            vec![answer],
            Vec::new(),
            vec![durable_next.clone()],
        );
        let mut next =
            ResponsesFrameRequestState::prepare(Some(&repeated.state), &next, &encoder, usize::MAX)
                .unwrap();
        let request = body(&next.request_body);
        assert_eq!(request["store"], true);
        assert_eq!(request["caching"], json!({"type":"enabled"}));
        assert_eq!(request["previous_response_id"], "resp_first");
        durable_suffix.extend(lower(&durable_next));
        assert_eq!(input(&next.request_body), durable_suffix);
        assert!(request.get("instructions").is_none());
        assert!(request.get("tools").is_none());

        let stored_answer = CanonicalInputItem::assistant_text("stored answer", None);
        next.state
            .append_public_output(0, &stored_answer, lower(&stored_answer).remove(0))
            .unwrap();
        next.state.record_cached_response("resp_next_stored", None);
        let last_input = ephemeral_user("last user input");
        let last = delta(
            5,
            revision(4),
            vec![stored_answer],
            Vec::new(),
            vec![last_input.clone()],
        );
        let last =
            ResponsesFrameRequestState::prepare(Some(&next.state), &last, &encoder, usize::MAX)
                .unwrap();
        assert_eq!(
            body(&last.request_body)["previous_response_id"],
            "resp_next_stored"
        );
        assert_eq!(input(&last.request_body), lower(&last_input));
    }

    #[test]
    fn ark_ephemeral_main_without_a_stored_parent_keeps_only_durable_history() {
        let encoder = ark_encoder();
        let retained = CanonicalInputItem::assistant_text("retained", None);
        let initial = frame_with_ephemeral(
            1,
            None,
            Vec::new(),
            Vec::new(),
            vec![system("policy"), retained.clone()],
            vec![ephemeral_user("first request only")],
        );
        let mut initial = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        let answer = CanonicalInputItem::assistant_text("retained answer", None);
        initial
            .append_public_output(
                0,
                &answer,
                encoder
                    .lower_canonical_item(&answer)
                    .unwrap()
                    .into_parts()
                    .1
                    .remove(0),
            )
            .unwrap();
        assert!(matches!(
            initial.clone().make_temporary(&encoder),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
        initial.record_cached_response("resp_not_stored", None);
        assert!(initial.ark_cache.as_ref().unwrap().response.is_none());
        initial.clone().make_temporary(&encoder).unwrap();

        let repeated = frame_with_ephemeral(
            2,
            Some(revision(1)),
            vec![answer],
            Vec::new(),
            Vec::new(),
            vec![ephemeral_user("second request only")],
        );
        let mut repeated =
            ResponsesFrameRequestState::prepare(Some(&initial), &repeated, &encoder, usize::MAX)
                .unwrap();
        let request = body(&repeated.request_body);
        assert_eq!(request["store"], false);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(
            &input(&repeated.request_body)[..2],
            initial.wire_input.as_slice()
        );
        repeated
            .state
            .record_cached_response("resp_still_not_stored", None);
        assert!(repeated
            .state
            .ark_cache
            .as_ref()
            .unwrap()
            .response
            .is_none());
        repeated.state.clone().make_temporary(&encoder).unwrap();

        let next = delta(3, revision(2), Vec::new(), Vec::new(), Vec::new());
        let mut next =
            ResponsesFrameRequestState::prepare(Some(&repeated.state), &next, &encoder, usize::MAX)
                .unwrap();
        let request = body(&next.request_body);
        assert_eq!(request["store"], true);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["input"][0]["role"], "system");
        assert_eq!(
            &input(&next.request_body)[1..],
            initial.wire_input.as_slice()
        );
        next.state.record_cached_response("resp_stored", None);
        next.state.make_temporary(&encoder).unwrap();
    }

    #[test]
    fn temporary_local_ark_replays_private_history_and_only_current_ephemeral_input() {
        let mut encoder = ark_encoder();
        encoder.set_parallel_tool_calls(true);
        let tool = ToolDefinition::new("lookup", "Look up an account.", json!({"type":"object"}))
            .unwrap()
            .with_strict(true);
        let retained = ephemeral_user("durable main input");
        let answer = CanonicalInputItem::assistant_text("durable main answer", None);
        let initial = frame_with_ephemeral_and_tools(
            1,
            None,
            Vec::new(),
            Vec::new(),
            vec![system("policy"), retained.clone()],
            vec![
                ephemeral_developer("first chronology"),
                ephemeral_user("second chronology"),
            ],
            vec![tool.clone()],
        );
        let mut main = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        let private = json!({"type":"reasoning", "encrypted_content":"opaque main artifact"});
        main.append_private_output(0, PrivateOutputKind::Reasoning, private)
            .unwrap();
        let lower =
            |item: &CanonicalInputItem| encoder.lower_canonical_item(item).unwrap().into_parts().1;
        main.append_public_output(1, &answer, lower(&answer).remove(0))
            .unwrap();
        main.record_cached_response("unstored_main", None);
        let frozen_wire = main.wire_input.clone();
        let mut checkpoint = main.clone();
        checkpoint.make_temporary(&encoder).unwrap();
        assert!(matches!(
            checkpoint.temporary_parent.as_ref().unwrap().lineage,
            super::TemporaryArkLineage::Local(_)
        ));

        let current = ephemeral_developer("current judgment chronology");
        let child_frame = frame_with_ephemeral_and_tools(
            2,
            None,
            vec![retained.clone(), answer.clone()],
            Vec::new(),
            vec![system("policy")],
            vec![current.clone()],
            vec![tool.clone()],
        );
        let mut child = ResponsesFrameRequestState::prepare(
            Some(&checkpoint),
            &child_frame,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        let request = body(&child.request_body);
        assert_eq!(request["store"], false);
        assert!(request.get("caching").is_none());
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["instructions"], main.instructions);
        assert_eq!(request["parallel_tool_calls"], true);
        assert_eq!(request["tools"][0]["name"], "lookup");
        assert_eq!(request["tools"][0]["strict"], true);
        let expected: Vec<_> = frozen_wire.iter().cloned().chain(lower(&current)).collect();
        assert_eq!(input(&child.request_body), expected);
        assert_eq!(child.state.wire_input, frozen_wire);

        let child_private =
            json!({"type":"reasoning", "encrypted_content":"opaque child artifact"});
        let child_answer = CanonicalInputItem::assistant_text("child answer", None);
        child
            .state
            .append_private_output(0, PrivateOutputKind::Reasoning, child_private)
            .unwrap();
        child
            .state
            .append_public_output(1, &child_answer, lower(&child_answer).remove(0))
            .unwrap();
        child.state.record_cached_response("unstored_child", None);

        // Main advances independently after the checkpoint was frozen.
        let advanced_frame = frame_with_ephemeral_and_tools(
            2,
            Some(revision(1)),
            vec![answer],
            Vec::new(),
            vec![ephemeral_user("new main input")],
            vec![ephemeral_developer("new main chronology")],
            vec![tool.clone()],
        );
        let advanced =
            ResponsesFrameRequestState::prepare(Some(&main), &advanced_frame, &encoder, usize::MAX)
                .unwrap();
        assert!(advanced.state.wire_input.len() > frozen_wire.len());
        assert_eq!(main.wire_input, frozen_wire);

        // A child without any ephemeral input remains unstored, uploads its
        // full private history, and does not acquire Main's newer input.
        let continuation = frame_with_ephemeral_and_tools(
            3,
            Some(revision(2)),
            vec![child_answer],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![tool.clone()],
        );
        let continued = ResponsesFrameRequestState::prepare(
            Some(&child.state),
            &continuation,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        let request = body(&continued.request_body);
        assert_eq!(request["store"], false);
        assert!(request.get("caching").is_none());
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(input(&continued.request_body), child.state.wire_input);
        assert!(continued.state.ark_cache.is_none());

        let sibling = ResponsesFrameRequestState::prepare(
            Some(&checkpoint),
            &child_frame,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(input(&sibling.request_body), expected);
        assert_eq!(checkpoint.wire_input, frozen_wire);
    }

    #[test]
    fn temporary_local_ark_rejects_unsealed_or_changed_history_and_configuration() {
        let encoder = ark_encoder();
        let retained = ephemeral_user("durable input");
        let tool = ToolDefinition::new("lookup", "original description", json!({"type":"object"}))
            .unwrap();
        let initial = frame_with_ephemeral_and_tools(
            1,
            None,
            Vec::new(),
            Vec::new(),
            vec![system("policy"), retained.clone()],
            vec![ephemeral_developer("chronology")],
            vec![tool.clone()],
        );
        let mut state = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        assert!(state.clone().make_temporary(&encoder).is_err());
        state
            .append_private_output(
                0,
                PrivateOutputKind::Reasoning,
                json!({"type":"reasoning", "encrypted_content":"original private artifact"}),
            )
            .unwrap();
        state.record_cached_response("not_stored", None);

        for status in ["in_progress", "incomplete"] {
            let mut unfinished = state.clone();
            unfinished.wire_input[1]["status"] = json!(status);
            unfinished.record_cached_response("unfinished", None);
            assert!(unfinished.make_temporary(&encoder).is_err());
        }
        let mut pending = state.clone();
        let call = CanonicalInputItem::tool_call("call", "lookup", "{}").unwrap();
        pending.append_public_output(
            1, &call, json!({"type":"function_call", "call_id":"call", "name":"lookup", "arguments":"{}"}),
        ).unwrap();
        pending.record_cached_response("pending_tool", None);
        assert!(pending.make_temporary(&encoder).is_err());

        let mut corrupted = state.clone();
        corrupted.wire_input[1]["encrypted_content"] = json!("changed private artifact");
        assert!(corrupted.make_temporary(&encoder).is_err());
        let mut checkpoint = state;
        checkpoint.make_temporary(&encoder).unwrap();
        let valid = frame_with_ephemeral_and_tools(
            2,
            None,
            vec![retained.clone()],
            Vec::new(),
            vec![system("policy")],
            Vec::new(),
            vec![tool.clone()],
        );
        let mut changed_parent = checkpoint.clone();
        changed_parent.temporary_parent.as_mut().unwrap().wire_input[1]["encrypted_content"] =
            json!("changed parent");
        assert!(ResponsesFrameRequestState::prepare(
            Some(&changed_parent),
            &valid,
            &encoder,
            usize::MAX,
        )
        .is_err());
        let mut changed_wire = checkpoint.clone();
        changed_wire.wire_input[1]["encrypted_content"] = json!("changed retained history");
        assert!(ResponsesFrameRequestState::prepare(
            Some(&changed_wire),
            &valid,
            &encoder,
            usize::MAX,
        )
        .is_err());
        let changed_tool =
            ToolDefinition::new("lookup", "changed description", json!({"type":"object"}))
                .unwrap()
                .with_strict(true);
        for incompatible in [
            frame_with_ephemeral_and_tools(
                2,
                None,
                vec![retained.clone()],
                Vec::new(),
                vec![system("changed policy")],
                Vec::new(),
                vec![tool],
            ),
            frame_with_ephemeral_and_tools(
                2,
                None,
                vec![retained],
                Vec::new(),
                vec![system("policy")],
                Vec::new(),
                vec![changed_tool],
            ),
        ] {
            assert!(ResponsesFrameRequestState::prepare(
                Some(&checkpoint),
                &incompatible,
                &encoder,
                usize::MAX,
            )
            .is_err());
        }
        let mut changed_parallel = encoder.clone();
        changed_parallel.set_parallel_tool_calls(true);
        assert!(ResponsesFrameRequestState::prepare(
            Some(&checkpoint),
            &valid,
            &changed_parallel,
            usize::MAX,
        )
        .is_err());
        let changed_canonical = full(
            2,
            vec![ephemeral_user("changed durable input")],
            vec![system("policy")],
            Vec::new(),
        );
        assert!(matches!(
            ResponsesFrameRequestState::prepare(
                Some(&checkpoint),
                &changed_canonical,
                &encoder,
                usize::MAX
            ),
            Err(ResponsesFrameRequestFault::CoverageMismatch)
        ));
    }

    #[test]
    fn ark_parent_proof_rejects_changed_private_wire_content_even_at_the_same_length() {
        let encoder = ark_encoder();
        let first = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("retained", None)],
            Vec::new(),
        );
        let mut first = ResponsesFrameRequestState::prepare(None, &first, &encoder, usize::MAX)
            .unwrap()
            .state;
        first
            .append_private_output(
                0,
                PrivateOutputKind::Reasoning,
                json!({"type":"reasoning", "encrypted_content":"original"}),
            )
            .unwrap();
        first.record_cached_response("resp_first", None);
        first.wire_input[1]["encrypted_content"] = json!("changed");
        assert!(matches!(
            first.clone().make_temporary(&encoder),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));

        let next = frame_with_ephemeral(
            2,
            Some(revision(1)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![ephemeral_user("request only")],
        );
        let next =
            ResponsesFrameRequestState::prepare(Some(&first), &next, &encoder, usize::MAX).unwrap();
        let request = body(&next.request_body);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["store"], false);
        assert!(next
            .state
            .ark_cache
            .as_ref()
            .unwrap()
            .local_checkpoint
            .is_none());
        assert!(matches!(
            next.state.clone().make_temporary(&encoder),
            Err(ResponsesFrameRequestFault::TemporaryCheckpointUnavailable)
        ));
    }

    #[test]
    fn ark_full_tool_changes_and_expired_cursors_start_new_chains() {
        let encoder = ark_encoder();
        let initial = full(
            1,
            Vec::new(),
            vec![
                system("policy"),
                CanonicalInputItem::assistant_text("retained", None),
            ],
            vec!["lookup"],
        );
        let mut initial = ResponsesFrameRequestState::prepare(None, &initial, &encoder, usize::MAX)
            .unwrap()
            .state;
        initial.record_cached_response("resp_first", None);
        let changed_tools = frame(
            revision(2),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(1),
            },
            FrameBasis::DeltaFrom(revision(1)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["search"],
        );
        let changed = ResponsesFrameRequestState::prepare(
            Some(&initial),
            &changed_tools,
            &encoder,
            usize::MAX,
        )
        .unwrap();
        let request = body(&changed.request_body);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["tools"][0]["name"], "search");
        assert_eq!(request["input"][0]["role"], "system");
        assert_eq!(
            &request["input"].as_array().unwrap()[1..],
            initial.wire_input.as_slice()
        );

        let full = full(
            2,
            Vec::new(),
            vec![
                system("new policy"),
                CanonicalInputItem::assistant_text("retained", None),
            ],
            vec!["lookup"],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&initial), &full, &encoder, usize::MAX)
                .unwrap();
        assert!(body(&prepared.request_body)
            .get("previous_response_id")
            .is_none());
        assert_eq!(input(&prepared.request_body)[0]["role"], "system");

        initial.record_cached_response("resp_expired", Some(0));
        let same_tools = frame(
            revision(2),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(1),
            },
            FrameBasis::DeltaFrom(revision(1)),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec!["lookup"],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&initial), &same_tools, &encoder, usize::MAX)
                .unwrap();
        assert!(body(&prepared.request_body)
            .get("previous_response_id")
            .is_none());
        assert_eq!(tool_names(&prepared.request_body), vec!["lookup"]);

        initial.record_cached_response("resp_live", None);
        let mut parallel_encoder = encoder.clone();
        parallel_encoder.set_parallel_tool_calls(true);
        let prepared = ResponsesFrameRequestState::prepare(
            Some(&initial),
            &same_tools,
            &parallel_encoder,
            usize::MAX,
        )
        .unwrap();
        let request = body(&prepared.request_body);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["parallel_tool_calls"], true);
        assert_eq!(tool_names(&prepared.request_body), vec!["lookup"]);
    }

    #[test]
    fn ark_compaction_discards_the_remote_cursor() {
        let encoder = ark_encoder();
        let first = full(
            1,
            Vec::new(),
            vec![
                CanonicalInputItem::assistant_text("first", None),
                CanonicalInputItem::assistant_text("last", None),
            ],
            Vec::new(),
        );
        let mut first = ResponsesFrameRequestState::prepare(None, &first, &encoder, usize::MAX)
            .unwrap()
            .state;
        first.record_cached_response("resp_first", None);
        let next = delta(2, revision(1), Vec::new(), Vec::new(), Vec::new());
        let source = first.compaction_source().unwrap();
        let replacement = vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary"}]}),
        ];
        let compacted = first
            .with_parallel_compaction(&source, &replacement, &next, &encoder)
            .unwrap()
            .unwrap();
        let next =
            ResponsesFrameRequestState::prepare(Some(&compacted), &next, &encoder, usize::MAX)
                .unwrap();
        let request = body(&next.request_body);
        assert!(request.get("previous_response_id").is_none());
        assert_eq!(request["input"][0], replacement[0]);
    }

    #[test]
    fn ark_upload_budget_is_incremental_but_context_budget_includes_the_cached_prefix() {
        let encoder = ark_encoder();
        let first = full(
            1,
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("x".repeat(4096), None)],
            Vec::new(),
        );
        let mut first = ResponsesFrameRequestState::prepare(None, &first, &encoder, usize::MAX)
            .unwrap()
            .state;
        first.record_cached_response("resp_first", None);
        let next = delta(
            2,
            revision(1),
            Vec::new(),
            Vec::new(),
            vec![CanonicalInputItem::assistant_text("next", None)],
        );
        let prepared =
            ResponsesFrameRequestState::prepare(Some(&first), &next, &encoder, usize::MAX).unwrap();
        let upload_len = prepared.request_body.len();
        assert!(prepared.context_bytes > upload_len + 4096);
        assert!(
            ResponsesFrameRequestState::prepare(Some(&first), &next, &encoder, upload_len).is_ok()
        );
        assert!(matches!(
            ResponsesFrameRequestState::prepare(Some(&first), &next, &encoder, upload_len - 1),
            Err(ResponsesFrameRequestFault::Encoding(
                CodexHttpV1Error::SerializedRequestBodyLimit
            ))
        ));

        let mut small = profile();
        small.constraints.context_window =
            ContextWindow::Tokens(NonZeroU64::new((upload_len.div_ceil(4) + 64) as u64).unwrap());
        let next = Frame::from_compiled(
            revision(2),
            target(),
            epoch(),
            TargetContinuity::Accepted {
                epoch: epoch(),
                revision: revision(1),
            },
            small,
            FrameBasis::DeltaFrom(revision(1)),
            FrameSubmission::from_compiled(
                Vec::new(),
                Vec::new(),
                ProjectionSubmission::new(vec![CanonicalInputItem::assistant_text("next", None)]),
                ToolCatalog::new(Vec::new()).unwrap(),
                Vec::new(),
            ),
        )
        .unwrap();
        let mut measured = None;
        let prepared = ResponsesFrameRequestState::prepare_with_measurements(
                Some(&first),
                &next,
                &encoder,
                upload_len,
                &mut measured
            ).unwrap();
        assert_eq!(measured, Some(upload_len));
        assert!(prepared.context_bytes > prepared.request_body.len() + 4096);
    }
}
