//! OpenAI Responses adapter for the execution runtime's single provider port.
//!
//! AgentView owns canonical history, request encoding, typed events, terminal
//! validation, and retry policy. `async-openai` is intentionally limited to
//! validated OpenAI configuration: its typed SSE decoder logs malformed event
//! bodies before callers can redact them, so this adapter parses SSE itself.

use std::{
    collections::BTreeMap,
    num::{NonZeroU128, NonZeroU64},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
#[cfg(feature = "legacy-provider-port")]
use std::{future::Future, sync::Mutex, task::Poll};

#[cfg(feature = "legacy-provider-port")]
use ::async_openai::config::Config;
use ::async_openai::config::OpenAIConfig;
#[cfg(feature = "legacy-provider-port")]
use async_trait::async_trait;
use eventsource_stream::Event;
#[cfg(feature = "legacy-provider-port")]
use eventsource_stream::{EventStreamError, Eventsource};
#[cfg(feature = "legacy-provider-port")]
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Map, Value};
use url::{Host, Url};

#[cfg(feature = "legacy-provider-port")]
#[allow(
    deprecated,
    reason = "the Responses adapter retains a feature-gated ProviderPort compatibility path"
)]
use crate::component::execution::{ProviderPort, RenderedProjection};
use crate::{
    component::execution::{
        reaction::{
            ContextWindow, FrameCapabilities, FrameConstraints, FrameProfile, FrameRevision,
            ReactionPortFault, ReactionPortFaultKind, TargetDeclaration, TargetEpoch,
            TargetIdentity,
        },
        ProviderFault, ProviderIdentity, ToolCall,
    },
    provider::codex_http_v1::CodexHttpV1Encoder,
};
#[cfg(feature = "legacy-provider-port")]
use crate::{
    component::execution::{
        ProviderEvent, ProviderEventStream, ProviderFaultCode, ToolOutput, ToolOutputSink,
    },
    llm_call::TextTurnEvent,
};

use self::call_observation::CallObserver;
#[cfg(feature = "legacy-provider-port")]
use self::continuation::{OpenAiContinuation, ResponsesInputGateReady};
use self::request_observation::RequestObserver;
use self::usage::ResponseUsageObserver;
#[cfg(feature = "legacy-provider-port")]
use self::{
    output::{CompletedOpenAiOutput, OpenAiOutputLedger},
    usage::{observe_response_usage, validated_response_usage},
};

#[cfg(feature = "legacy-provider-port")]
mod artifact_binding;
pub(super) mod call_observation;
#[allow(
    dead_code,
    reason = "Chat Completions is retained as a private compatibility implementation"
)]
mod chat_completions;
#[cfg(feature = "legacy-provider-port")]
mod continuation;
mod faults;
mod frame_request;
mod native_reaction;
mod output;
mod parallel_compaction;
pub(super) mod reaction_fault;
pub(super) mod request_observation;
mod responses_observation;
mod stream_observation;
mod transport;
pub(super) mod usage;

#[cfg(feature = "legacy-provider-port")]
use self::artifact_binding::OpenAiInlineArtifactBinding;
pub use self::call_observation::{
    OpenAiResponsesCallEvent, OpenAiResponsesCallKind, OpenAiResponsesCallOutcome,
    OpenAiResponsesCallSnapshot,
};
use self::faults::{
    has_unsupported_completed_item, has_unsupported_content_part, has_unsupported_lifecycle_item,
    is_native_tool_event, OpenAiBodyStreamFault,
};
#[cfg(feature = "legacy-provider-port")]
use self::faults::{
    output_limit_fault, redacted_status_fault, request_transport_fault, required_string,
    response_body_limit_fault, response_completed_ledger_fault, response_event_envelope_fault,
    response_event_shape_fault, response_output_item_added_fault, response_stream_completion_fault,
    serialized_request_body_limit_fault, stream_error_code, stream_event_limit_fault,
    stream_transport_fault, unsupported_content_part_fault, unsupported_output_item_fault,
    OpenAiApi, ResponseEventReason,
};
pub use self::parallel_compaction::{
    CompactionContext, CompactionPolicy, ContextEstimate, ContextRatioPolicy,
    DefaultCompactionPolicy, ParallelCompactionFault, ParallelCompactionMonitor,
    ParallelCompactionPhase, ParallelCompactionStatus, TokenThresholdPolicy,
};
pub use self::request_observation::OpenAiResponsesRequestSnapshot;
pub use self::responses_observation::{
    OpenAiResponsesFrameBasis, OpenAiResponsesObservation, OpenAiResponsesObservationError,
    OpenAiResponsesObserver, OpenAiResponsesRequestPreparationDiagnostic,
    OpenAiResponsesRequestPreparationReason, OpenAiResponsesTransportDiagnostic,
    OpenAiResponsesTransportPhase,
};
pub use self::stream_observation::{OpenAiResponsesStreamEvent, OpenAiResponsesStreamEventKind};
pub use self::usage::OpenAiResponsesUsage;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_OUTPUT_TEXT_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_RESPONSES_SERIALIZED_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CHAT_COMPLETIONS_SERIALIZED_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_RESPONSES_FRAME_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_RESPONSES_COMPONENT_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_CHAT_COMPLETIONS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_CHAT_COMPLETIONS_COMPONENT_BYTES: usize = 4 * 1024 * 1024;
static NEXT_RESPONSES_TARGET_ID: AtomicU64 = AtomicU64::new(1);

/// IP address family used for the HTTP client's first TCP connection.
///
/// With an HTTP proxy this controls the connection to the proxy; the proxy
/// chooses its own upstream address family. This does not bind a network
/// interface: the operating system still selects the route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenAiIpFamily {
    /// Preserve the system resolver and HTTP client's address selection.
    #[default]
    Auto,
    /// Connect using IPv4 only, with no fallback to IPv6.
    Ipv4,
}

/// Validated connection inputs shared by the OpenAI HTTP adapters.
pub struct AsyncOpenAiTransportConfig {
    api_base: String,
    api_key: String,
    bypass_environment_proxy: bool,
    ip_family: OpenAiIpFamily,
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
    read_timeout: Duration,
    max_response_body_bytes: usize,
    max_sse_event_bytes: usize,
    max_output_text_bytes: usize,
    max_responses_serialized_request_body_bytes: usize,
    max_chat_completions_serialized_request_body_bytes: usize,
    responses_frame_limits: OpenAiFrameLimits,
    chat_completions_frame_limits: OpenAiFrameLimits,
}

/// Canonical delivery budgets, independent of the model's context capacity.
struct OpenAiFrameLimits {
    max_frame_bytes: usize,
    max_component_bytes: usize,
    reserved_output_tokens: Option<u64>,
}

impl OpenAiFrameLimits {
    fn constraints(&self, context_window: ContextWindow) -> FrameConstraints {
        FrameConstraints {
            max_frame_bytes: self.max_frame_bytes,
            max_component_bytes: self.max_component_bytes,
            context_window,
            reserved_output_tokens: self.reserved_output_tokens,
        }
    }
}

impl AsyncOpenAiTransportConfig {
    /// Builds model-independent HTTP connection and delivery configuration.
    /// Model identity and context capacity are supplied together in model options.
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        let api_base = api_base.into();
        let parsed =
            Url::parse(&api_base).map_err(|error| AsyncOpenAiConfigError::InvalidApiBase {
                message: error.to_string(),
            })?;
        let bypass_environment_proxy = has_loopback_host(&parsed);
        let scheme_is_allowed = match parsed.scheme() {
            "https" => true,
            "http" => bypass_environment_proxy,
            _ => false,
        };
        let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
        if !scheme_is_allowed
            || parsed.host_str().is_none()
            || has_userinfo
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(AsyncOpenAiConfigError::InvalidApiBase {
                message: "expected HTTPS, or HTTP with a loopback host, without userinfo, query, or fragment"
                    .to_owned(),
            });
        }

        let api_key = api_key.into();
        if api_key.is_empty() {
            return Err(AsyncOpenAiConfigError::EmptyApiKey);
        }
        if api_key
            .chars()
            .any(|character| !character.is_ascii() || character.is_ascii_control())
        {
            return Err(AsyncOpenAiConfigError::InvalidApiKey);
        }

        Ok(Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            api_key,
            bypass_environment_proxy,
            ip_family: OpenAiIpFamily::default(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: Some(DEFAULT_REQUEST_TIMEOUT),
            read_timeout: DEFAULT_READ_TIMEOUT,
            max_response_body_bytes: DEFAULT_MAX_RESPONSE_BODY_BYTES,
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
            max_output_text_bytes: DEFAULT_MAX_OUTPUT_TEXT_BYTES,
            max_responses_serialized_request_body_bytes:
                DEFAULT_MAX_RESPONSES_SERIALIZED_REQUEST_BODY_BYTES,
            max_chat_completions_serialized_request_body_bytes:
                DEFAULT_MAX_CHAT_COMPLETIONS_SERIALIZED_REQUEST_BODY_BYTES,
            responses_frame_limits: OpenAiFrameLimits {
                max_frame_bytes: DEFAULT_MAX_RESPONSES_FRAME_BYTES,
                max_component_bytes: DEFAULT_MAX_RESPONSES_COMPONENT_BYTES,
                reserved_output_tokens: None,
            },
            chat_completions_frame_limits: OpenAiFrameLimits {
                max_frame_bytes: DEFAULT_MAX_CHAT_COMPLETIONS_FRAME_BYTES,
                max_component_bytes: DEFAULT_MAX_CHAT_COMPLETIONS_COMPONENT_BYTES,
                reserved_output_tokens: None,
            },
        })
    }

    /// Selects the IP address family for the client's first TCP connection.
    ///
    /// Defaults to [`OpenAiIpFamily::Auto`]. This also applies to the connection
    /// to an environment-configured proxy, but does not control the proxy's
    /// upstream connection or bind a network interface.
    pub fn with_ip_family(self, ip_family: OpenAiIpFamily) -> Self {
        Self { ip_family, ..self }
    }

    /// Replaces all transport deadlines with explicit non-zero values.
    pub fn with_timeouts(
        self,
        connect_timeout: Duration,
        request_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        // Callers supply these budgets before transport initialization. Reject
        // only the invalid configuration: a zero budget would immediately end
        // every request/read instead of letting an accepted reaction proceed.
        validate_timeout("connect_timeout", connect_timeout)?;
        validate_timeout("request_timeout", request_timeout)?;
        validate_timeout("read_timeout", read_timeout)?;
        Ok(Self {
            connect_timeout,
            request_timeout: Some(request_timeout),
            read_timeout,
            ..self
        })
    }

    /// Uses connection and idle-read deadlines without a total request deadline.
    ///
    /// Each successful network read resets the idle budget. A reply can keep
    /// streaming for as long as data arrives within that budget; its length
    /// alone does not cause a timeout. This also removes any total deadline
    /// previously supplied through [`Self::with_timeouts`].
    pub fn with_stream_timeouts(
        self,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        // Callers own these deployment budgets before transport initialization.
        // Zero would fail every connection/read immediately, so reject only this
        // invalid configuration instead of interrupting an accepted reaction.
        validate_timeout("connect_timeout", connect_timeout)?;
        validate_timeout("read_timeout", read_timeout)?;
        Ok(Self {
            connect_timeout,
            request_timeout: None,
            read_timeout,
            ..self
        })
    }

    /// Replaces the cumulative HTTP body, one SSE event, and output text limits.
    pub fn with_response_limits(
        self,
        max_response_body_bytes: usize,
        max_sse_event_bytes: usize,
        max_output_text_bytes: usize,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        validate_limit("max_response_body_bytes", max_response_body_bytes)?;
        validate_limit("max_sse_event_bytes", max_sse_event_bytes)?;
        validate_limit("max_output_text_bytes", max_output_text_bytes)?;
        Ok(Self {
            max_response_body_bytes,
            max_sse_event_bytes,
            max_output_text_bytes,
            ..self
        })
    }

    /// Replaces the OpenAI Responses serialized outbound request body byte limit.
    ///
    /// The limit is applied to the exact final JSON body after continuation
    /// reconciliation and compaction, before an HTTP request is constructed.
    pub fn with_responses_serialized_request_body_limit(
        self,
        max_serialized_request_body_bytes: usize,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        if max_serialized_request_body_bytes == 0 {
            return Err(AsyncOpenAiConfigError::InvalidSerializedRequestBodyLimit);
        }
        Ok(Self {
            max_responses_serialized_request_body_bytes: max_serialized_request_body_bytes,
            ..self
        })
    }

    /// Replaces canonical Frame byte budgets and the reserved output budget.
    ///
    /// Byte limits apply to AgentView's canonical Frame encoding. The native
    /// Responses port uses ceil(serialized context bytes / 4) plus the output
    /// reserve to trigger compaction. This estimate never rejects a request;
    /// the exact wire body retains its independent byte limit.
    /// Context capacity always comes from the [`ModelSpec`](super::ModelSpec)
    /// supplied to the encoder's request options.
    pub fn with_responses_frame_limits(
        self,
        max_frame_bytes: usize,
        max_component_bytes: usize,
        reserved_output_tokens: Option<u64>,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        let limits = OpenAiFrameLimits {
            max_frame_bytes,
            max_component_bytes,
            reserved_output_tokens,
        };
        // Only canonical budgets are validated here; model metadata arrives
        // when the provider is constructed.
        responses_frame_profile(limits.constraints(ContextWindow::NotApplicable))?;
        Ok(Self {
            responses_frame_limits: limits,
            ..self
        })
    }

    /// Replaces the Chat Completions serialized outbound request body byte limit.
    ///
    /// The limit is applied to the exact final JSON body after history
    /// reconciliation, before transport handoff.
    #[allow(dead_code, reason = "used by the private Chat Completions tests")]
    fn with_chat_completions_serialized_request_body_limit(
        self,
        max_serialized_request_body_bytes: usize,
    ) -> Result<Self, chat_completions::ChatCompletionsConfigError> {
        if max_serialized_request_body_bytes == 0 {
            return Err(
                chat_completions::ChatCompletionsConfigError::InvalidSerializedRequestBodyLimit,
            );
        }
        Ok(Self {
            max_chat_completions_serialized_request_body_bytes: max_serialized_request_body_bytes,
            ..self
        })
    }

    /// Replaces canonical Frame byte budgets and the reserved output budget for
    /// the OpenAI Chat Completions reaction target.
    ///
    /// These limits apply to AgentView's canonical Frame encoding. The exact
    /// serialized Chat request retains its independent transport limit. Model
    /// context capacity comes from OpenAiChatCompletionsOptions.
    #[allow(dead_code, reason = "used by the private Chat Completions tests")]
    fn with_chat_completions_frame_limits(
        self,
        max_frame_bytes: usize,
        max_component_bytes: usize,
        reserved_output_tokens: Option<u64>,
    ) -> Result<Self, chat_completions::ChatCompletionsConfigError> {
        let limits = OpenAiFrameLimits {
            max_frame_bytes,
            max_component_bytes,
            reserved_output_tokens,
        };
        chat_completions_frame_profile(limits.constraints(ContextWindow::NotApplicable))?;
        Ok(Self {
            chat_completions_frame_limits: limits,
            ..self
        })
    }
}

fn responses_frame_profile(
    constraints: FrameConstraints,
) -> Result<FrameProfile, AsyncOpenAiConfigError> {
    let profile = FrameProfile::new(
        constraints,
        FrameCapabilities::new(true)
            .with_native_tool_calls(true)
            .with_text_delta_output(true)
            .with_decision(true),
    );
    profile
        .validate()
        .map_err(|_| AsyncOpenAiConfigError::InvalidResponsesFrameProfile)?;
    Ok(profile)
}

fn chat_completions_frame_profile(
    constraints: FrameConstraints,
) -> Result<FrameProfile, chat_completions::ChatCompletionsConfigError> {
    let profile = FrameProfile::new(
        constraints,
        FrameCapabilities::new(true).with_text_delta_output(true),
    );
    profile
        .validate()
        .map_err(|_| chat_completions::ChatCompletionsConfigError::InvalidFrameProfile)?;
    Ok(profile)
}

fn next_responses_target_identity() -> Result<TargetIdentity, AsyncOpenAiConfigError> {
    NEXT_RESPONSES_TARGET_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map(|value| {
            TargetIdentity::new(
                NonZeroU128::new(u128::from(value))
                    .expect("Responses target identity counter starts at one"),
            )
        })
        .map_err(|_| AsyncOpenAiConfigError::ResponsesTargetIdentityExhausted)
}

fn validate_timeout(name: &'static str, timeout: Duration) -> Result<(), AsyncOpenAiConfigError> {
    if timeout.is_zero() {
        return Err(AsyncOpenAiConfigError::InvalidTimeout { name });
    }
    Ok(())
}

fn validate_limit(name: &'static str, limit: usize) -> Result<(), AsyncOpenAiConfigError> {
    if limit == 0 {
        return Err(AsyncOpenAiConfigError::InvalidResponseLimit { name });
    }
    Ok(())
}

fn has_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// OpenAI Responses implementation of the execution runtime's provider port.
///
/// Implements [`ForkableReactionPort`](crate::component::execution::reaction::ForkableReactionPort)
/// for closed Frame-native sessions. Forks retain wire history and private
/// reasoning/compaction artifacts with independent target and worker state.
/// HTTP clients, observer callbacks, and the explicit compaction policy object
/// are shared; any interior policy state is consequently shared too.
pub struct AsyncOpenAiResponsesProvider {
    client: reqwest::Client,
    config: OpenAIConfig,
    identity: ProviderIdentity,
    encoder: CodexHttpV1Encoder,
    read_timeout: Duration,
    sse_event_timeout: Option<Duration>,
    max_response_body_bytes: usize,
    max_sse_event_bytes: usize,
    max_output_text_bytes: usize,
    max_responses_serialized_request_body_bytes: usize,
    #[cfg(feature = "legacy-provider-port")]
    artifact_binding: Option<OpenAiInlineArtifactBinding>,
    #[cfg(feature = "legacy-provider-port")]
    continuation: Option<OpenAiContinuation>,
    #[cfg(feature = "legacy-provider-port")]
    tool_outputs: Arc<Mutex<ToolOutputStaging>>,
    response_usage_observer: Option<Arc<ResponseUsageObserver>>,
    request_observer: Option<Arc<RequestObserver>>,
    call_observer: Option<Arc<CallObserver>>,
    stream_observer: Option<Arc<stream_observation::StreamObserver>>,
    observer: Option<Arc<dyn OpenAiResponsesObserver>>,
    compaction_observer: Option<Arc<dyn OpenAiResponsesObserver>>,
    observation_failed: Arc<AtomicBool>,
    execution_mode: ResponsesExecutionMode,
    reaction_target: ResponsesReactionTarget,
    reaction_frame: Option<frame_request::ResponsesFrameRequestState>,
    parallel_compaction: parallel_compaction::ParallelCompaction,
    parallel_compaction_enabled: bool,
    forced_compaction_enabled: bool,
}

/// HTTP connection policy and observation sinks shared by JSON and SSE adapters.
/// No Responses history, remote cursor, worker or target identity crosses here.
#[derive(Clone)]
pub(super) struct SharedHttpTransport {
    pub(super) client: reqwest::Client,
    pub(super) config: OpenAIConfig,
    pub(super) constraints: FrameConstraints,
    pub(super) read_timeout: Duration,
    pub(super) max_response_body_bytes: usize,
    pub(super) max_serialized_request_body_bytes: usize,
    pub(super) response_usage_observer: Option<Arc<ResponseUsageObserver>>,
    pub(super) request_observer: Option<Arc<RequestObserver>>,
    pub(super) call_observer: Option<Arc<CallObserver>>,
    pub(super) observer: Option<Arc<dyn OpenAiResponsesObserver>>,
}

impl SharedHttpTransport {
    pub(super) fn initialize(
        config: AsyncOpenAiTransportConfig,
        model: super::ModelSpec,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        let constraints = config
            .responses_frame_limits
            .constraints(ContextWindow::Tokens(model.context_window_tokens()));
        let initialized = transport::initialize(config)?;
        Ok(Self {
            client: initialized.client,
            config: initialized.config,
            constraints,
            read_timeout: initialized.read_timeout,
            max_response_body_bytes: initialized.max_response_body_bytes,
            max_serialized_request_body_bytes: initialized
                .max_responses_serialized_request_body_bytes,
            response_usage_observer: None,
            request_observer: None,
            call_observer: None,
            observer: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponsesExecutionMode {
    Unclaimed,
    #[cfg(feature = "legacy-provider-port")]
    Legacy,
    FrameNative,
}

#[derive(Debug)]
pub(super) struct ResponsesReactionTarget {
    identity: TargetIdentity,
    epoch: TargetEpoch,
    accepted_revision: Option<FrameRevision>,
    profile: FrameProfile,
    terminal_fault: Option<ReactionPortFault>,
}

impl ResponsesReactionTarget {
    pub(super) fn new(profile: FrameProfile) -> Result<Self, AsyncOpenAiConfigError> {
        Ok(Self {
            identity: next_responses_target_identity()?,
            epoch: TargetEpoch::new(NonZeroU64::MIN),
            accepted_revision: None,
            profile,
            terminal_fault: None,
        })
    }

    pub(super) fn declaration(&self) -> Result<TargetDeclaration, ReactionPortFault> {
        if let Some(fault) = self.terminal_fault {
            return Err(fault);
        }
        Ok(match self.accepted_revision {
            Some(revision) => TargetDeclaration::resume(revision, self.profile.clone()),
            None => TargetDeclaration::full(self.identity, self.epoch, self.profile.clone()),
        })
    }

    pub(super) fn accept(&mut self, revision: FrameRevision) {
        let accepted = TargetDeclaration::resume(revision, self.profile.clone());
        debug_assert_eq!(accepted.identity(), self.identity);
        debug_assert_eq!(accepted.continuity().epoch(), self.epoch);
        self.accepted_revision = Some(revision);
    }

    pub(super) fn lose_continuity(&mut self) {
        if self.terminal_fault.is_some() {
            return;
        }
        self.accepted_revision = None;
        let next_epoch = self
            .epoch
            .get()
            .get()
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .map(TargetEpoch::new);
        match next_epoch {
            Some(epoch) => self.epoch = epoch,
            None => self.terminal_fault = Some(declaration_state_lost_fault()),
        }
    }

    pub(super) fn record_fault(&mut self, fault: ReactionPortFault) {
        self.accepted_revision = None;
        match fault.kind() {
            ReactionPortFaultKind::Retryable => self.lose_continuity(),
            ReactionPortFaultKind::Terminal => {
                if self.terminal_fault.is_none() {
                    self.terminal_fault = Some(fault);
                }
            }
        }
    }
}

fn declaration_state_lost_fault() -> ReactionPortFault {
    reaction_fault::map_openai_fault(&reaction_fault::OpenAiReactionFailure::static_diagnostic(
        reaction_fault::OpenAiFailureClass::DeclarationStateLost,
        "Responses target declaration state is unavailable",
    ))
}

#[cfg(feature = "legacy-provider-port")]
#[derive(Debug, Default)]
struct ToolOutputStaging {
    calls: BTreeMap<u64, (String, Option<ToolOutput>)>,
}

#[cfg(feature = "legacy-provider-port")]
impl ToolOutputStaging {
    fn register(&mut self, ordinal: u64, call_id: String) -> Result<(), ()> {
        match self.calls.entry(ordinal) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((call_id, None));
                Ok(())
            }
            std::collections::btree_map::Entry::Occupied(_) => Err(()),
        }
    }

    fn ready(&self) -> Result<Vec<(u64, ToolOutput)>, ()> {
        self.calls
            .iter()
            .map(|(ordinal, (_, output))| output.clone().map(|output| (*ordinal, output)).ok_or(()))
            .collect()
    }

    fn consume(&mut self, receipt: &[(u64, ToolOutput)]) -> Result<(), ()> {
        if !self.matches_receipt(receipt) {
            return Err(());
        }
        for (ordinal, _) in receipt {
            self.calls.remove(ordinal).ok_or(())?;
        }
        Ok(())
    }

    fn matches_receipt(&self, receipt: &[(u64, ToolOutput)]) -> bool {
        if self.calls.len() != receipt.len() {
            return false;
        }
        for ((ordinal, (call_id, accepted)), (receipt_ordinal, output)) in
            self.calls.iter().zip(receipt)
        {
            if ordinal != receipt_ordinal
                || call_id != output.call_id()
                || accepted.as_ref() != Some(output)
            {
                return false;
            }
        }
        true
    }
}

#[cfg(feature = "legacy-provider-port")]
impl ToolOutputSink for Mutex<ToolOutputStaging> {
    fn register(&self, ordinal: u64, call_id: &str) -> Result<(), ()> {
        self.lock()
            .map_err(|_| ())?
            .register(ordinal, call_id.to_owned())
    }

    fn accept(&self, ordinal: u64, output: ToolOutput) -> Result<(), ()> {
        let mut staged = self.lock().map_err(|_| ())?;
        let (call_id, existing) = staged.calls.get_mut(&ordinal).ok_or(())?;
        if *call_id != output.call_id() || existing.is_some() {
            return Err(());
        }
        *existing = Some(output);
        Ok(())
    }
}

impl AsyncOpenAiResponsesProvider {
    pub fn new(
        config: AsyncOpenAiTransportConfig,
        identity: ProviderIdentity,
        encoder: CodexHttpV1Encoder,
    ) -> Self {
        Self::try_new(config, identity, encoder)
            .unwrap_or_else(|_| panic!("OpenAI transport initialization failed"))
    }

    /// Builds a Responses provider using the encoder's model context window.
    /// HTTP-client source errors remain private.
    pub fn try_new(
        config: AsyncOpenAiTransportConfig,
        identity: ProviderIdentity,
        encoder: CodexHttpV1Encoder,
    ) -> Result<Self, AsyncOpenAiConfigError> {
        let profile = responses_frame_profile(config.responses_frame_limits.constraints(
            ContextWindow::Tokens(encoder.model().context_window_tokens()),
        ))?;
        let initialized = transport::initialize(config)?;
        let reaction_target = ResponsesReactionTarget::new(profile)?;
        Ok(Self {
            client: initialized.client,
            config: initialized.config,
            identity,
            encoder,
            read_timeout: initialized.read_timeout,
            sse_event_timeout: initialized.sse_event_timeout,
            max_response_body_bytes: initialized.max_response_body_bytes,
            max_sse_event_bytes: initialized.max_sse_event_bytes,
            max_output_text_bytes: initialized.max_output_text_bytes,
            max_responses_serialized_request_body_bytes: initialized
                .max_responses_serialized_request_body_bytes,
            #[cfg(feature = "legacy-provider-port")]
            artifact_binding: None,
            #[cfg(feature = "legacy-provider-port")]
            continuation: None,
            #[cfg(feature = "legacy-provider-port")]
            tool_outputs: Arc::new(Mutex::new(ToolOutputStaging::default())),
            response_usage_observer: None,
            request_observer: None,
            call_observer: None,
            stream_observer: None,
            observer: None,
            compaction_observer: None,
            observation_failed: Arc::new(AtomicBool::new(false)),
            execution_mode: ResponsesExecutionMode::Unclaimed,
            reaction_target,
            reaction_frame: None,
            parallel_compaction: parallel_compaction::ParallelCompaction::new(
                DefaultCompactionPolicy::default(),
            ),
            parallel_compaction_enabled: true,
            forced_compaction_enabled: false,
        })
    }

    pub fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }

    /// Creates an independent, history-free target sharing this client's
    /// connection pool, model configuration, limits and observer sinks.
    /// No HTTP request, observer notification or background task starts here.
    pub fn fresh_session(&self) -> Result<Self, AsyncOpenAiConfigError> {
        Ok(Self {
            client: self.client.clone(),
            config: self.config.clone(),
            identity: self.identity.clone(),
            encoder: self.encoder.clone(),
            read_timeout: self.read_timeout,
            sse_event_timeout: self.sse_event_timeout,
            max_response_body_bytes: self.max_response_body_bytes,
            max_sse_event_bytes: self.max_sse_event_bytes,
            max_output_text_bytes: self.max_output_text_bytes,
            max_responses_serialized_request_body_bytes: self
                .max_responses_serialized_request_body_bytes,
            #[cfg(feature = "legacy-provider-port")]
            artifact_binding: None,
            #[cfg(feature = "legacy-provider-port")]
            continuation: None,
            #[cfg(feature = "legacy-provider-port")]
            tool_outputs: Arc::new(Mutex::new(ToolOutputStaging::default())),
            response_usage_observer: self.response_usage_observer.clone(),
            request_observer: self.request_observer.clone(),
            call_observer: self.call_observer.clone(),
            stream_observer: self.stream_observer.clone(),
            observer: self.observer.clone(),
            compaction_observer: self.compaction_observer.clone(),
            observation_failed: Arc::new(AtomicBool::new(false)),
            execution_mode: ResponsesExecutionMode::Unclaimed,
            reaction_target: ResponsesReactionTarget::new(self.reaction_target.profile.clone())?,
            reaction_frame: None,
            parallel_compaction: self.parallel_compaction.fork(),
            parallel_compaction_enabled: self.parallel_compaction_enabled,
            forced_compaction_enabled: self.forced_compaction_enabled,
        })
    }

    /// Replace the default local background compaction admission policy.
    /// Summaries use ordinary inference with the current model; no server
    /// compaction endpoint or extension is enabled.
    /// Native Responses enables DefaultCompactionPolicy automatically: a token
    /// threshold plus requested context < provider / 10. Custom policies replace
    /// both triggers. Requires endpoint support; ordinary requests never send
    /// server-side context_management. Does not apply to the legacy port.
    ///
    /// ```
    /// use agentview::provider::async_openai::{
    ///     AsyncOpenAiResponsesProvider, CompactionContext, DefaultCompactionPolicy,
    ///     TokenThresholdPolicy,
    /// };
    /// # fn built_in(provider: AsyncOpenAiResponsesProvider) {
    /// let policy = DefaultCompactionPolicy {
    ///     token_threshold: TokenThresholdPolicy {
    ///         token_limit: std::num::NonZeroU64::new(120_000),
    ///     },
    ///     ..Default::default()
    /// };
    /// let provider = provider.with_parallel_compaction(policy);
    /// let monitor = provider.parallel_compaction_monitor().unwrap();
    /// # }
    /// # fn custom(provider: AsyncOpenAiResponsesProvider) {
    /// let provider = provider.with_parallel_compaction(|context: &CompactionContext| {
    ///     context.requested_context.is_some_and(|requested| {
    ///         u128::from(requested.tokens) * 11 < u128::from(context.provider_context.tokens)
    ///     })
    /// });
    /// # }
    /// ```
    pub fn with_parallel_compaction(mut self, policy: impl CompactionPolicy + 'static) -> Self {
        self.parallel_compaction.replace_policy(policy);
        self.parallel_compaction_enabled = true;
        self
    }

    /// Disable background summarization. Independent request limits still apply.
    pub fn without_parallel_compaction(mut self) -> Self {
        self.parallel_compaction_enabled = false;
        self
    }

    /// Enable one bounded local summary attempt with the current model when an otherwise valid
    /// Frame's byte-based estimate exceeds the configured context window. The attempt shares the
    /// background worker and source deduplication, but remains enabled when
    /// `without_parallel_compaction()` disables policy-triggered work. A missing
    /// or failed summary does not reject an otherwise encodable request.
    pub fn with_forced_compaction(mut self) -> Self {
        self.forced_compaction_enabled = true;
        self
    }

    pub fn parallel_compaction_monitor(&self) -> Option<ParallelCompactionMonitor> {
        (self.parallel_compaction_enabled || self.forced_compaction_enabled)
            .then(|| self.parallel_compaction.monitor())
    }

    /// Observes exact bodies on the native ReactionPort path without exposing
    /// credentials or HTTP headers. Failure prevents successful completion.
    pub fn with_observer(mut self, observer: Arc<dyn OpenAiResponsesObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Observes the existing background/forced summary worker independently
    /// from foreground requests. A failed receipt prevents a Ready candidate.
    pub fn with_compaction_observer(mut self, observer: Arc<dyn OpenAiResponsesObserver>) -> Self {
        self.compaction_observer = Some(observer);
        self
    }

    /// Requests multiple function calls without changing native tool admission.
    pub fn with_parallel_tool_calls(mut self, enabled: bool) -> Self {
        self.encoder.set_parallel_tool_calls(enabled);
        self
    }

    /// Sets the next foreground request's optional cache comparison hint.
    /// None removes it. This hint is never sent to the summary worker and does
    /// not change provider continuity or canonical history.
    pub fn set_prompt_cache_comparison_response_id(
        &mut self,
        id: Option<String>,
    ) -> Result<(), AsyncOpenAiConfigError> {
        if id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(AsyncOpenAiConfigError::InvalidPromptCacheComparisonResponseId);
        }
        self.encoder.set_prompt_cache_comparison_response_id(id);
        Ok(())
    }

    /// Observes each exact Frame-native request after its first transport poll.
    ///
    /// The callback runs once after the provider accepts the Frame, even if the
    /// transport subsequently fails. Requests rejected before handoff are not
    /// observed. It receives the complete JSON body, including prompt contents,
    /// but no HTTP headers. This hook does not apply to legacy ProviderPort calls.
    ///
    /// The callback must be bounded and nonblocking; enqueue the owned snapshot
    /// for file I/O. A callback panic is contained and cannot undo the handoff.
    /// Capturing is disabled by default and allocates no snapshot when disabled.
    pub fn with_request_observer(
        mut self,
        observer: impl Fn(OpenAiResponsesRequestSnapshot) + Send + Sync + 'static,
    ) -> Self {
        self.request_observer = Some(Arc::new(observer));
        self
    }

    /// Observes every actual Frame-native foreground or summary HTTP attempt.
    ///
    /// Each first transport poll emits a Started event with a unique call ID;
    /// completion, failure, incomplete output and cancellation emit Finished.
    /// Summary workers retain their triggering Frame identity across tasks.
    /// Usage is provider-reported structured JSON; absent usage remains unknown.
    /// No prompt, output, URL, credentials or arbitrary headers are exposed.
    ///
    /// The callback must be bounded and nonblocking. Its panic is contained so
    /// diagnostics cannot alter a sent request or application output. Cleanup
    /// during another panic does not invoke the callback. Legacy ProviderPort
    /// calls are outside this native lifecycle contract.
    pub fn with_call_observer(
        mut self,
        observer: impl Fn(OpenAiResponsesCallEvent) + Send + Sync + 'static,
    ) -> Self {
        self.call_observer = Some(Arc::new(observer));
        self
    }

    /// Opt-in live diagnostics for native Responses HTTP attempts.
    ///
    /// Emits the exact request JSON, header arrival, nonempty network chunk
    /// sizes, decoded SSE fields and terminal status as transport is polled.
    /// IDs agree with `with_call_observer`, including on cancellation. Request
    /// and output contents are private; credentials, URLs and arbitrary headers
    /// are never included. Disabled by default with no request/output capture.
    ///
    /// The callback must be bounded and nonblocking: enqueue for expensive work.
    /// Panics are contained and cannot alter request, output or continuity.
    /// This hook does not apply to legacy ProviderPort or JSON adapters.
    pub fn with_stream_observer(
        mut self,
        observer: impl Fn(OpenAiResponsesStreamEvent) + Send + Sync + 'static,
    ) -> Self {
        self.stream_observer = Some(Arc::new(observer));
        self
    }

    /// Observes validated terminal usage without adding provider accounting to ProviderPort events.
    ///
    /// The callback runs synchronously while the response stream is polled, so it must remain
    /// bounded and nonblocking. It receives no raw response data and cannot change request,
    /// history, or reconciliation state. A callback panic is contained.
    pub fn with_response_usage_observer(
        mut self,
        observer: impl Fn(OpenAiResponsesUsage) + Send + Sync + 'static,
    ) -> Self {
        self.response_usage_observer = Some(Arc::new(observer));
        self
    }

    fn ensure_frame_native_mode(&self) -> Result<(), ReactionPortFault> {
        match self.execution_mode {
            ResponsesExecutionMode::Unclaimed | ResponsesExecutionMode::FrameNative => Ok(()),
            #[cfg(feature = "legacy-provider-port")]
            ResponsesExecutionMode::Legacy => Err(declaration_state_lost_fault()),
        }
    }

    #[cfg(feature = "legacy-provider-port")]
    fn ensure_legacy_mode(&self) -> Result<(), ProviderFault> {
        // Stored cursor coverage is maintained by the Frame-native state. A
        // legacy submission cannot advance that state and would later reuse a
        // cursor that omits its input, so reject this submission before HTTP.
        if self.encoder.session_caching_enabled() {
            return Err(ProviderFault::model_rejected(
                "Session caching requires the Frame-native Responses protocol",
            )
            .with_code(ProviderFaultCode::RequestPreparation));
        }
        match self.execution_mode {
            ResponsesExecutionMode::Unclaimed | ResponsesExecutionMode::Legacy => Ok(()),
            ResponsesExecutionMode::FrameNative => Err(ProviderFault::model_rejected(
                "OpenAI Responses provider is already using the Frame-native protocol",
            )
            .with_code(ProviderFaultCode::RequestPreparation)),
        }
    }

    #[cfg(feature = "legacy-provider-port")]
    fn staged_tool_output_receipt(&self) -> Result<Vec<(u64, ToolOutput)>, ProviderFault> {
        self.tool_outputs
            .lock()
            .map_err(|_| {
                ProviderFault::model_rejected("OpenAI tool result staging is unavailable")
            })?
            .ready()
            .map_err(|_| {
                ProviderFault::model_rejected("OpenAI pending tool call has no unique output")
                    .with_code(ProviderFaultCode::RequestPreparation)
            })
    }

    #[cfg(feature = "legacy-provider-port")]
    async fn start_stream<'a>(
        &'a mut self,
        gate: ResponsesInputGateReady,
    ) -> Result<ProviderEventStream<'a>, ProviderFault> {
        serde_json::from_slice::<Value>(&gate.request_body).map_err(|_| {
            ProviderFault::model_rejected("OpenAI request body is not one JSON value")
                .with_code(ProviderFaultCode::RequestPreparation)
        })?;
        let request = self
            .client
            .post(self.config.url("/responses"))
            .headers(self.config.headers())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(gate.request_body.clone())
            .build()
            .map_err(|_| {
                ProviderFault::retryable_transport("OpenAI API transport failed")
                    .with_code(ProviderFaultCode::RequestPreparation)
            })?;
        let client = self.client.clone();
        let execution_mode = &mut self.execution_mode;
        let continuation_slot = &mut self.continuation;
        let artifact_binding_slot = &mut self.artifact_binding;
        let encoder = self.encoder.clone();
        let sse_event_timeout = self.sse_event_timeout;
        let max_response_body_bytes = self.max_response_body_bytes;
        let max_sse_event_bytes = self.max_sse_event_bytes;
        let max_output_text_bytes = self.max_output_text_bytes;
        let max_serialized_request_body_bytes = self.max_responses_serialized_request_body_bytes;
        let handoff_staging = Arc::clone(&self.tool_outputs);
        let tool_output_sink: Arc<dyn ToolOutputSink> = self.tool_outputs.clone();
        let response_usage_observer = self.response_usage_observer.clone();
        let mut transport = Box::pin(client.execute(request));
        let mut gate = Some(gate);
        let first_response = futures::future::poll_fn(|cx| {
            // Gate validation is pre-handoff. The guard remains held through
            // this one non-blocking transport poll, so exact staging cannot
            // change between validation and consumption.
            let mut staged = handoff_staging.lock().map_err(|_| {
                ProviderFault::model_rejected("OpenAI tool result staging is unavailable")
            })?;
            let ready = gate.as_ref().expect("gate is present before handoff");
            if !staged.matches_receipt(&ready.staged_output_receipt) {
                return Poll::Ready(Err(ProviderFault::model_rejected(
                    "OpenAI tool result staging changed before handoff",
                )
                .with_code(ProviderFaultCode::RequestPreparation)));
            }
            match execution_mode {
                ResponsesExecutionMode::Unclaimed => {
                    *execution_mode = ResponsesExecutionMode::Legacy;
                }
                ResponsesExecutionMode::Legacy => {}
                ResponsesExecutionMode::FrameNative => {
                    return Poll::Ready(Err(ProviderFault::model_rejected(
                        "OpenAI Responses provider is already using the Frame-native protocol",
                    )
                    .with_code(ProviderFaultCode::RequestPreparation)));
                }
            }
            let response = transport
                .as_mut()
                .poll(cx)
                .map_err(|error| request_transport_fault(OpenAiApi::Responses, &error));
            let ready = gate.take().expect("gate is present before handoff");
            if staged.consume(&ready.staged_output_receipt).is_err() {
                return Poll::Ready(Err(ProviderFault::model_rejected(
                    "OpenAI tool result staging changed before handoff",
                )
                .with_code(ProviderFaultCode::RequestPreparation)));
            }
            // The immutable request was polled by reqwest before these facts
            // advance. ApplicationHost can now observe InputSubmitted after
            // execute returns without getting ahead of causal history.
            *continuation_slot = Some(ready.candidate);
            *artifact_binding_slot = Some(ready.artifact_binding);
            Poll::Ready(Ok(response))
        })
        .await?;
        let pending = async move {
            let response = match first_response {
                Poll::Ready(Ok(response)) => response,
                Poll::Ready(Err(error)) => return post_handoff_fault(error),
                Poll::Pending => match transport.await {
                    Ok(response) => response,
                    Err(error) => {
                        return post_handoff_fault(request_transport_fault(
                            OpenAiApi::Responses,
                            &error,
                        ));
                    }
                },
            };
            let status = response.status();
            if !status.is_success() {
                return post_handoff_fault(redacted_status_fault(OpenAiApi::Responses, status));
            }
            let is_event_stream = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|media_type| {
                    media_type.trim().eq_ignore_ascii_case("text/event-stream")
                });
            if !is_event_stream {
                return post_handoff_fault(
                    ProviderFault::retryable_transport(
                        "OpenAI API returned a successful non-SSE response",
                    )
                    .with_code(ProviderFaultCode::ResponseContentType),
                );
            }
            if response.content_length().is_some_and(|content_length| {
                content_length > u64::try_from(max_response_body_bytes).unwrap_or(u64::MAX)
            }) {
                return post_handoff_fault(response_body_limit_fault(OpenAiApi::Responses));
            }

            let mut response_body_bytes = 0_usize;
            let mut sse_wire_limiter = SseWireLimiter::new(max_sse_event_bytes);
            let response_stream = response.bytes_stream().map(move |chunk| {
                let chunk = chunk.map_err(|error| {
                    OpenAiBodyStreamFault::ClassifiedTransport(stream_error_code(&error))
                })?;
                let next_size = response_body_bytes
                    .checked_add(chunk.len())
                    .ok_or(OpenAiBodyStreamFault::BodyLimit)?;
                if next_size > max_response_body_bytes {
                    return Err(OpenAiBodyStreamFault::BodyLimit);
                }
                sse_wire_limiter.observe(&chunk)?;
                response_body_bytes = next_size;
                Ok(chunk)
            });
            let state = OpenAiStreamState {
                stream: response_stream.eventsource(),
                completed_output: None,
                continuation_slot,
                artifact_binding_slot,
                response_completed: false,
                terminal_published: false,
                finished: false,
                last_sequence: None,
                output_ledger: OpenAiOutputLedger::default(),
                native_tools: NativeToolLedger::default(),
                output_text_bytes: 0,
                encoder,
                sse_event_timeout,
                max_sse_event_bytes,
                max_output_text_bytes,
                max_serialized_request_body_bytes,
                tool_output_sink,
                response_usage_observer,
            };
            let mapped = futures::stream::unfold(state, move |mut state| async move {
                if state.finished {
                    return None;
                }

                loop {
                    let event = match transport::next_sse_event(
                        state.stream.next(),
                        state.sse_event_timeout,
                    )
                    .await
                    {
                        Err(_) => {
                            state.finished = true;
                            return Some((
                                Err(ProviderFault::retryable_transport(
                                    "OpenAI streaming response read timed out",
                                )
                                .with_code(ProviderFaultCode::StreamTimeout)),
                                state,
                            ));
                        }
                        Ok(Some(Err(EventStreamError::Transport(
                            OpenAiBodyStreamFault::ClassifiedTransport(code),
                        )))) => {
                            state.finished = true;
                            return Some((
                                Err(stream_transport_fault(OpenAiApi::Responses, code)),
                                state,
                            ));
                        }
                        Ok(Some(Err(EventStreamError::Transport(
                            OpenAiBodyStreamFault::BodyLimit,
                        )))) => {
                            state.finished = true;
                            return Some((
                                Err(response_body_limit_fault(OpenAiApi::Responses)),
                                state,
                            ));
                        }
                        Ok(Some(Err(EventStreamError::Transport(
                            OpenAiBodyStreamFault::EventLimit,
                        )))) => {
                            state.finished = true;
                            return Some((
                                Err(stream_event_limit_fault(OpenAiApi::Responses)),
                                state,
                            ));
                        }
                        Ok(Some(Ok(event))) => event,
                        Ok(None) => {
                            if state.terminal_published {
                                return None;
                            }
                            let result = finish_openai_stream(&mut state);
                            state.finished = true;
                            return Some((result, state));
                        }
                        Ok(Some(Err(_))) => {
                            state.finished = true;
                            return Some((
                                Err(ProviderFault::retryable_transport(
                                    "OpenAI API returned an invalid streaming response",
                                )
                                .with_code(ProviderFaultCode::StreamDecode)),
                                state,
                            ));
                        }
                    };
                    if sse_event_size(&event)
                        .is_none_or(|event_size| event_size > state.max_sse_event_bytes)
                    {
                        state.finished = true;
                        return Some((Err(stream_event_limit_fault(OpenAiApi::Responses)), state));
                    }
                    if event.data == "[DONE]" {
                        if state.terminal_published {
                            return None;
                        }
                        let result = finish_openai_stream(&mut state);
                        state.finished = true;
                        return Some((result, state));
                    }
                    let event_json = match serde_json::from_str::<Value>(&event.data) {
                        Ok(event_json) => event_json,
                        Err(_) => {
                            state.finished = true;
                            return Some((
                                Err(ProviderFault::retryable_transport(
                                    "OpenAI API returned an invalid streaming response",
                                )
                                .with_code(ProviderFaultCode::ResponseEventJson)),
                                state,
                            ));
                        }
                    };
                    let frame = match serde_json::from_value::<OpenAiWireEvent>(event_json) {
                        Ok(frame) => frame,
                        Err(_) => {
                            state.finished = true;
                            return Some((
                                Err(response_event_envelope_fault(
                                    "OpenAI streaming event has an invalid shape",
                                )),
                                state,
                            ));
                        }
                    };
                    if let Err(error) = advance_sequence(
                        &mut state.last_sequence,
                        &frame.event_type,
                        &frame.payload,
                    ) {
                        state.finished = true;
                        return Some((Err(error), state));
                    }
                    if state.response_completed {
                        state.finished = true;
                        return Some((
                            Err(response_event_shape_fault(
                                &frame.event_type,
                                ResponseEventReason::TerminalOrder,
                                ProviderFault::model_rejected(
                                    "OpenAI stream emitted an event after response.completed",
                                ),
                            )),
                            state,
                        ));
                    }

                    let lifecycle_identity_fault = |fault| {
                        response_event_shape_fault(
                            &frame.event_type,
                            ResponseEventReason::LifecycleIdentity,
                            fault,
                        )
                    };
                    let ledger_mismatch_fault = |fault| {
                        response_event_shape_fault(
                            &frame.event_type,
                            ResponseEventReason::LedgerMismatch,
                            fault,
                        )
                    };
                    match frame.event_type.as_str() {
                        "response.created" => {
                            if let Err(error) =
                                state.output_ledger.record_response_created(&frame.payload)
                            {
                                state.finished = true;
                                return Some((Err(lifecycle_identity_fault(error)), state));
                            }
                        }
                        "response.in_progress" => {
                            if let Err(error) = state
                                .output_ledger
                                .record_response_in_progress(&frame.payload)
                            {
                                state.finished = true;
                                return Some((Err(lifecycle_identity_fault(error)), state));
                            }
                        }
                        "response.content_part.added" => {
                            if has_unsupported_content_part(&frame.payload) {
                                state.finished = true;
                                return Some((Err(unsupported_content_part_fault()), state));
                            }
                            if let Err(error) = state
                                .output_ledger
                                .record_content_part_added(&frame.payload)
                            {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.content_part.done" => {
                            if has_unsupported_content_part(&frame.payload) {
                                state.finished = true;
                                return Some((Err(unsupported_content_part_fault()), state));
                            }
                            if let Err(error) =
                                state.output_ledger.record_content_part_done(&frame.payload)
                            {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.output_text.delta" => {
                            let delta = match required_string(&frame.payload, "delta") {
                                Ok(delta) => delta,
                                Err(error) => {
                                    state.finished = true;
                                    return Some((Err(ledger_mismatch_fault(error)), state));
                                }
                            };
                            if exceeds_limit(
                                state.output_text_bytes,
                                delta.len(),
                                state.max_output_text_bytes,
                            ) {
                                state.finished = true;
                                return Some((
                                    Err(output_limit_fault(OpenAiApi::Responses)),
                                    state,
                                ));
                            }
                            let dispatch = match state
                                .output_ledger
                                .record_text_delta(&frame.payload, &delta)
                            {
                                Ok(dispatch) => dispatch,
                                Err(error) => {
                                    state.finished = true;
                                    return Some((Err(ledger_mismatch_fault(error)), state));
                                }
                            };
                            state.output_text_bytes += delta.len();
                            if dispatch {
                                let output_index = frame
                                    .payload
                                    .get("output_index")
                                    .and_then(Value::as_u64)
                                    .ok_or_else(|| {
                                        ledger_mismatch_fault(ProviderFault::model_rejected(
                                            "OpenAI text delta is missing output identity",
                                        ))
                                    });
                                let output_index = match output_index {
                                    Ok(output_index) => output_index,
                                    Err(error) => {
                                        state.finished = true;
                                        return Some((Err(error), state));
                                    }
                                };
                                let phase = state.output_ledger.message_phase(output_index);
                                let Some(continuation) = state.continuation_slot.as_mut() else {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI local history is unavailable",
                                        )),
                                        state,
                                    ));
                                };
                                let Some(artifact_binding) = state.artifact_binding_slot.as_ref()
                                else {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI continuation artifact binding is unavailable",
                                        )),
                                        state,
                                    ));
                                };
                                if let Err(error) = continuation.record_text_partial_bounded(
                                    output_index,
                                    &delta,
                                    phase,
                                    artifact_binding,
                                    &state.encoder,
                                    state.max_serialized_request_body_bytes,
                                ) {
                                    state.finished = true;
                                    let fault = if error.is_serialized_request_body_limit() {
                                        serialized_request_body_limit_fault()
                                    } else {
                                        ProviderFault::model_rejected(
                                            "OpenAI partial output could not be retained",
                                        )
                                    };
                                    return Some((Err(fault), state));
                                }
                                return Some((
                                    Ok(ProviderEvent::Text(TextTurnEvent::TextDelta(delta))),
                                    state,
                                ));
                            }
                        }
                        "response.output_text.annotation.added" => {
                            if let Err(error) = state
                                .output_ledger
                                .record_text_annotation_added(&frame.payload)
                            {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.output_text.done" => {
                            let text = match required_string(&frame.payload, "text") {
                                Ok(text) => text,
                                Err(error) => {
                                    state.finished = true;
                                    return Some((Err(ledger_mismatch_fault(error)), state));
                                }
                            };
                            if text.len() > state.max_output_text_bytes {
                                state.finished = true;
                                return Some((
                                    Err(output_limit_fault(OpenAiApi::Responses)),
                                    state,
                                ));
                            }
                            if let Err(error) =
                                state.output_ledger.record_text_done(&frame.payload, &text)
                            {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.reasoning_text.delta" | "response.reasoning_text.done" => {
                            if let Err(error) = state.output_ledger.record_reasoning_text(
                                &frame.payload,
                                frame.event_type == "response.reasoning_text.done",
                            ) {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        // Terminal capability rejection takes precedence over reconciliation faults;
                        // the fixed message matches the ledger contract without reading error text.
                        "response.completed" if has_unsupported_completed_item(&frame.payload) => {
                            if has_native_function_call_completed(&frame.payload) {
                                if let Err(error) = state.native_tools.completed(&frame.payload) {
                                    state.finished = true;
                                    return Some((Err(ledger_mismatch_fault(error)), state));
                                }
                                let mut reconciled = frame.payload.clone();
                                if let Some(output) = reconciled
                                    .get_mut("response")
                                    .and_then(|response| response.get_mut("output"))
                                    .and_then(Value::as_array_mut)
                                {
                                    output.retain(|item| {
                                        item.get("type").and_then(Value::as_str)
                                            != Some("function_call")
                                    });
                                }
                                let retained_output_is_empty = reconciled
                                    .get("response")
                                    .and_then(|response| response.get("output"))
                                    .and_then(Value::as_array)
                                    .is_some_and(Vec::is_empty);
                                if retained_output_is_empty {
                                    let completed_output = CompletedOpenAiOutput {
                                        output_items: Vec::new(),
                                        wire_items: Vec::new(),
                                        final_text: String::new(),
                                        output_text_bytes: 0,
                                    };
                                    match finish_accepted_response(
                                        &mut state,
                                        &frame.payload,
                                        completed_output,
                                    ) {
                                        Ok(event) => return Some((Ok(event), state)),
                                        Err(error) => {
                                            state.finished = true;
                                            return Some((Err(error), state));
                                        }
                                    }
                                }
                                match state.output_ledger.complete(&reconciled) {
                                    Ok(completed_output) => {
                                        match finish_accepted_response(
                                            &mut state,
                                            &frame.payload,
                                            completed_output,
                                        ) {
                                            Ok(event) => return Some((Ok(event), state)),
                                            Err(error) => {
                                                state.finished = true;
                                                return Some((Err(error), state));
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        state.finished = true;
                                        return Some((
                                            Err(ledger_mismatch_fault(error.into_provider_fault())),
                                            state,
                                        ));
                                    }
                                }
                            }
                            state.finished = true;
                            return Some((Err(unsupported_output_item_fault()), state));
                        }
                        "response.completed" => {
                            match state.output_ledger.complete(&frame.payload) {
                                Ok(completed_output) => {
                                    match finish_accepted_response(
                                        &mut state,
                                        &frame.payload,
                                        completed_output,
                                    ) {
                                        Ok(event) => return Some((Ok(event), state)),
                                        Err(error) => {
                                            state.finished = true;
                                            return Some((Err(error), state));
                                        }
                                    }
                                }
                                Err(error) => {
                                    state.finished = true;
                                    let ledger_reason = error.response_ledger_reason();
                                    let message_text_reason = error.response_message_text_reason();
                                    let completed_reconciliation =
                                        error.response_completed_reconciliation();
                                    let output_identity_reason =
                                        error.response_output_identity_reason();
                                    let output_identity_detail =
                                        error.response_output_identity_detail();
                                    return Some((
                                        Err(response_completed_ledger_fault(
                                            ledger_reason,
                                            message_text_reason,
                                            completed_reconciliation,
                                            output_identity_reason,
                                            output_identity_detail,
                                            error.into_provider_fault(),
                                        )),
                                        state,
                                    ));
                                }
                            }
                        }
                        // Unsupported item types are capability rejections before lifecycle validation.
                        "response.output_item.added" => {
                            if has_unsupported_lifecycle_item(&frame.payload)
                                && native_function_call(&frame.payload).is_none()
                            {
                                state.finished = true;
                                return Some((Err(unsupported_output_item_fault()), state));
                            }
                            if native_function_call(&frame.payload).is_some() {
                                if let Err(error) = state.native_tools.added(&frame.payload) {
                                    state.finished = true;
                                    return Some((Err(ledger_mismatch_fault(error)), state));
                                }
                                continue;
                            }
                            if let Err(error) = state.output_ledger.record_added(&frame.payload) {
                                state.finished = true;
                                let reason = error.response_ledger_reason();
                                return Some((
                                    Err(response_output_item_added_fault(
                                        reason,
                                        error.into_provider_fault(),
                                    )),
                                    state,
                                ));
                            }
                        }
                        "response.function_call_arguments.delta" => {
                            if let Err(error) = state.native_tools.delta(&frame.payload) {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.function_call_arguments.done" => {
                            if let Err(error) = state.native_tools.arguments_done(&frame.payload) {
                                state.finished = true;
                                return Some((Err(ledger_mismatch_fault(error)), state));
                            }
                        }
                        "response.output_item.done" => {
                            if has_unsupported_lifecycle_item(&frame.payload)
                                && native_function_call(&frame.payload).is_none()
                            {
                                state.finished = true;
                                return Some((Err(unsupported_output_item_fault()), state));
                            }
                            if native_function_call(&frame.payload).is_some() {
                                let call = match state.native_tools.item_done(&frame.payload) {
                                    Ok(call) => call,
                                    Err(error) => {
                                        state.finished = true;
                                        return Some((Err(ledger_mismatch_fault(error)), state));
                                    }
                                };
                                let ordinal = match frame
                                    .payload
                                    .get("output_index")
                                    .and_then(Value::as_u64)
                                {
                                    Some(ordinal) => ordinal,
                                    None => {
                                        state.finished = true;
                                        return Some((
                                            Err(ledger_mismatch_fault(
                                                ProviderFault::model_rejected(
                                                    "OpenAI function call is missing output identity",
                                                ),
                                            )),
                                            state,
                                        ));
                                    }
                                };
                                let Some(continuation) = state.continuation_slot.as_mut() else {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI local history is unavailable",
                                        )),
                                        state,
                                    ));
                                };
                                if continuation.append_tool_call(&call).is_err() {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI tool call ledger rejected an item",
                                        )),
                                        state,
                                    ));
                                }
                                let call = match call
                                    .with_output_sink(ordinal, state.tool_output_sink.clone())
                                {
                                    Ok(call) => call,
                                    Err(()) => {
                                        state.finished = true;
                                        return Some((
                                            Err(ProviderFault::model_rejected(
                                                "OpenAI tool result staging rejected a call",
                                            )),
                                            state,
                                        ));
                                    }
                                };
                                return Some((Ok(ProviderEvent::ToolCall(call)), state));
                            }
                            let sealed_private =
                                match state.output_ledger.record_done(&frame.payload) {
                                    Ok(sealed_private) => sealed_private,
                                    Err(error) => {
                                        state.finished = true;
                                        return Some((Err(lifecycle_identity_fault(error)), state));
                                    }
                                };
                            let output_index = frame
                                .payload
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .expect("validated output_item.done has output_index");
                            if let Some((text, phase)) =
                                state.output_ledger.message_text(output_index)
                            {
                                let Some(continuation) = state.continuation_slot.as_mut() else {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI local history is unavailable",
                                        )),
                                        state,
                                    ));
                                };
                                if continuation
                                    .seal_text_output(output_index, text, phase)
                                    .is_err()
                                {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI sealed output could not be retained",
                                        )),
                                        state,
                                    ));
                                }
                            }
                            if let Some(sealed_private) = sealed_private {
                                let Some(continuation) = state.continuation_slot.as_mut() else {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI local history is unavailable",
                                        )),
                                        state,
                                    ));
                                };
                                if continuation.seal_private_output(sealed_private).is_err() {
                                    state.finished = true;
                                    return Some((
                                        Err(ProviderFault::model_rejected(
                                            "OpenAI sealed private output could not be retained",
                                        )),
                                        state,
                                    ));
                                }
                            }
                        }
                        "response.failed" | "response.incomplete" | "error" => {
                            state.finished = true;
                            return Some((
                                Err(ProviderFault::model_rejected(format!(
                                    "OpenAI stream terminated with {}",
                                    frame.event_type
                                ))),
                                state,
                            ));
                        }
                        event_type if is_native_tool_event(event_type) => {
                            state.finished = true;
                            return Some((
                                Err(ProviderFault::model_rejected(
                                    "native OpenAI tool events are not supported by this adapter version",
                                )),
                                state,
                            ));
                        }
                        event_type if event_type.starts_with("response.output_") => {
                            state.finished = true;
                            return Some((
                                Err(response_event_shape_fault(
                                    &frame.event_type,
                                    ResponseEventReason::UnsupportedOutput,
                                    ProviderFault::model_rejected(
                                        "OpenAI API returned an unsupported output event",
                                    ),
                                )),
                                state,
                            ));
                        }
                        _ => {}
                    }
                }
            });
            Box::pin(mapped) as ProviderEventStream
        };
        Ok(Box::pin(futures::stream::once(pending).flatten()))
    }
}

#[async_trait]
#[cfg(feature = "legacy-provider-port")]
#[allow(
    deprecated,
    reason = "this impl preserves the legacy Responses ProviderPort contract"
)]
impl ProviderPort for AsyncOpenAiResponsesProvider {
    async fn execute<'a>(
        &'a mut self,
        projection: RenderedProjection,
    ) -> Result<ProviderEventStream<'a>, ProviderFault> {
        self.ensure_legacy_mode()?;
        if projection.decision().is_some()
            || projection.nodes().iter().any(|node| {
                node.items().iter().any(|item| {
                    matches!(
                        item,
                        crate::transcript::CanonicalInputItem::DecisionRequest { .. }
                            | crate::transcript::CanonicalInputItem::DecisionOutput { .. }
                    )
                })
            })
        {
            return Err(ProviderFault::model_rejected(
                "Decision declarations require the frame-native ReactionPort",
            )
            .with_code(ProviderFaultCode::RequestPreparation));
        }
        if projection.nodes().iter().any(|node| {
            node.items()
                .iter()
                .enumerate()
                .any(|(index, _)| node.is_ephemeral_item(index))
        }) {
            return Err(ProviderFault::model_rejected(
                "Ephemeral prompts require the frame-native ReactionPort",
            )
            .with_code(ProviderFaultCode::RequestPreparation));
        }
        let staged_tool_outputs = self.staged_tool_output_receipt()?;
        let prepared = OpenAiContinuation::prepare_bounded(
            self.continuation.as_ref(),
            self.artifact_binding.as_ref(),
            &staged_tool_outputs,
            projection,
            &self.encoder,
            self.max_responses_serialized_request_body_bytes,
        )
        .map_err(|error| {
            if error.is_serialized_request_body_limit() {
                serialized_request_body_limit_fault()
            } else {
                ProviderFault::model_rejected("OpenAI continuation preparation failed")
                    .with_code(ProviderFaultCode::RequestPreparation)
            }
        })?;
        if prepared.request_body.len() > self.max_responses_serialized_request_body_bytes {
            return Err(serialized_request_body_limit_fault());
        }
        self.start_stream(prepared).await
    }
}

#[cfg(feature = "legacy-provider-port")]
struct OpenAiStreamState<'a, S> {
    stream: S,
    completed_output: Option<CompletedOpenAiOutput>,
    continuation_slot: &'a mut Option<OpenAiContinuation>,
    artifact_binding_slot: &'a mut Option<OpenAiInlineArtifactBinding>,
    response_completed: bool,
    terminal_published: bool,
    finished: bool,
    last_sequence: Option<u64>,
    output_ledger: OpenAiOutputLedger,
    native_tools: NativeToolLedger,
    output_text_bytes: usize,
    encoder: CodexHttpV1Encoder,
    sse_event_timeout: Option<Duration>,
    max_sse_event_bytes: usize,
    max_output_text_bytes: usize,
    max_serialized_request_body_bytes: usize,
    tool_output_sink: Arc<dyn ToolOutputSink>,
    response_usage_observer: Option<Arc<ResponseUsageObserver>>,
}

struct SseWireLimiter {
    max_event_bytes: usize,
    event_bytes: usize,
    line_has_content: bool,
    pending_carriage_return: bool,
}

impl SseWireLimiter {
    const fn new(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            event_bytes: 0,
            line_has_content: false,
            pending_carriage_return: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) -> Result<(), OpenAiBodyStreamFault> {
        for byte in bytes {
            if self.pending_carriage_return {
                if *byte == b'\n' {
                    self.add_wire_byte()?;
                    self.finish_line();
                    self.pending_carriage_return = false;
                    continue;
                }
                self.finish_line();
                self.pending_carriage_return = false;
            }

            self.add_wire_byte()?;
            match *byte {
                b'\r' => self.pending_carriage_return = true,
                b'\n' => self.finish_line(),
                _ => self.line_has_content = true,
            }
        }
        Ok(())
    }

    fn add_wire_byte(&mut self) -> Result<(), OpenAiBodyStreamFault> {
        self.event_bytes = self
            .event_bytes
            .checked_add(1)
            .ok_or(OpenAiBodyStreamFault::EventLimit)?;
        if self.event_bytes > self.max_event_bytes {
            return Err(OpenAiBodyStreamFault::EventLimit);
        }
        Ok(())
    }

    fn finish_line(&mut self) {
        if !self.line_has_content {
            self.event_bytes = 0;
        }
        self.line_has_content = false;
    }
}

fn sse_event_size(event: &Event) -> Option<usize> {
    event
        .data
        .len()
        .checked_add(event.event.len())?
        .checked_add(event.id.len())
}

fn exceeds_limit(current: usize, additional: usize, limit: usize) -> bool {
    current
        .checked_add(additional)
        .is_none_or(|total| total > limit)
}

#[cfg(feature = "legacy-provider-port")]
fn post_handoff_fault<'a>(fault: ProviderFault) -> ProviderEventStream<'a> {
    Box::pin(futures::stream::once(async move { Err(fault) }))
}

#[cfg(feature = "legacy-provider-port")]
fn finish_openai_stream<S>(
    state: &mut OpenAiStreamState<'_, S>,
) -> Result<ProviderEvent, ProviderFault> {
    if !state.response_completed {
        return Err(response_stream_completion_fault(
            ProviderFault::retryable_transport("OpenAI stream ended without response.completed"),
        ));
    }
    let completed = state.completed_output.as_ref().ok_or_else(|| {
        response_stream_completion_fault(ProviderFault::model_rejected(
            "OpenAI response.completed has no reconciled output",
        ))
    })?;
    let candidate = state.continuation_slot.as_ref().cloned().ok_or_else(|| {
        ProviderFault::model_rejected("OpenAI continuation candidate is unavailable")
    })?;
    let output_items = completed.output_items.clone();
    let wire_items = completed.wire_items.clone();
    let final_text = completed.final_text.clone();
    let mut candidate = candidate
        .with_outputs(output_items, wire_items)
        .map_err(|_| {
            ProviderFault::model_rejected("OpenAI output could not be retained for continuation")
        })?;
    candidate.complete_open_outputs().map_err(|_| {
        ProviderFault::model_rejected("OpenAI output lifecycle left open local history")
    })?;
    if candidate.has_pending_tool_calls() {
        *state.continuation_slot = Some(candidate);
        return Ok(ProviderEvent::Text(TextTurnEvent::TextComplete(final_text)));
    }
    let artifact_binding = state.artifact_binding_slot.as_ref().ok_or_else(|| {
        ProviderFault::model_rejected("OpenAI continuation artifact binding is unavailable")
            .with_code(ProviderFaultCode::RequestPreparation)
    })?;
    let retained_snapshot = candidate
        .encode_retained_snapshot_bounded(
            artifact_binding,
            &state.encoder,
            state.max_serialized_request_body_bytes,
        )
        .map_err(|error| {
            if error.is_serialized_request_body_limit() {
                serialized_request_body_limit_fault()
            } else {
                ProviderFault::model_rejected(
                    "OpenAI retained continuation snapshot preparation failed",
                )
                .with_code(ProviderFaultCode::RequestPreparation)
            }
        })?;
    if retained_snapshot.len() > state.max_serialized_request_body_bytes {
        return Err(serialized_request_body_limit_fault());
    }
    *state.continuation_slot = Some(candidate);
    Ok(ProviderEvent::Text(TextTurnEvent::TextComplete(final_text)))
}

#[cfg(feature = "legacy-provider-port")]
fn finish_accepted_response<S>(
    state: &mut OpenAiStreamState<'_, S>,
    payload: &Map<String, Value>,
    completed_output: CompletedOpenAiOutput,
) -> Result<ProviderEvent, ProviderFault> {
    if completed_output.output_text_bytes > state.max_output_text_bytes {
        return Err(output_limit_fault(OpenAiApi::Responses));
    }
    let response_usage = validated_response_usage(payload)?;
    state.completed_output = Some(completed_output);
    state.response_completed = true;
    let event = finish_openai_stream(state)?;
    observe_response_usage(&state.response_usage_observer, response_usage);
    state.terminal_published = true;
    Ok(event)
}

#[cfg(feature = "legacy-provider-port")]
impl<S> Drop for OpenAiStreamState<'_, S> {
    fn drop(&mut self) {
        if self.terminal_published {
            return;
        }
        if let Some(continuation) = self.continuation_slot.as_mut() {
            continuation.abort_open_outputs();
        }
    }
}

#[cfg(feature = "legacy-provider-port")]
fn advance_sequence(
    previous: &mut Option<u64>,
    event_type: &str,
    payload: &Map<String, Value>,
) -> Result<(), ProviderFault> {
    // Some gateways omit event numbers; retain the last known number across gaps.
    let Some(sequence) = payload.get("sequence_number") else {
        return Ok(());
    };
    let sequence = sequence.as_u64().ok_or_else(|| {
        response_event_shape_fault(
            event_type,
            ResponseEventReason::Sequence,
            ProviderFault::retryable_transport(
                "OpenAI streaming event has invalid sequence_number",
            ),
        )
    })?;
    if previous.is_some_and(|previous| sequence <= previous) {
        return Err(response_event_shape_fault(
            event_type,
            ResponseEventReason::Sequence,
            ProviderFault::model_rejected(
                "OpenAI streaming sequence_number is not strictly increasing",
            ),
        ));
    }
    *previous = Some(sequence);
    Ok(())
}

#[derive(Default)]
struct NativeToolLedger {
    calls: BTreeMap<u64, NativeToolCallLifecycle>,
}

struct NativeToolCallLifecycle {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    arguments_done: bool,
    sealed: bool,
}

impl NativeToolLedger {
    fn added(&mut self, payload: &Map<String, Value>) -> Result<(), ProviderFault> {
        let output_index = native_output_index(payload)?;
        let item = native_item(payload)?;
        if item.get("status").and_then(Value::as_str) != Some("in_progress")
            // Ark omits the initial arguments field; an explicitly supplied
            // value must still be the empty string before argument deltas.
            || item
                .get("arguments")
                .is_some_and(|arguments| arguments.as_str() != Some(""))
        {
            return Err(native_tool_fault());
        }
        let lifecycle = NativeToolCallLifecycle {
            item_id: native_string(item, "id")?,
            call_id: native_string(item, "call_id")?,
            name: native_string(item, "name")?,
            arguments: String::new(),
            arguments_done: false,
            sealed: false,
        };
        if self.calls.insert(output_index, lifecycle).is_some() {
            return Err(native_tool_fault());
        }
        Ok(())
    }

    fn delta(&mut self, payload: &Map<String, Value>) -> Result<(), ProviderFault> {
        let call = self.call_mut(payload)?;
        if call.arguments_done {
            return Err(native_tool_fault());
        }
        call.arguments
            .push_str(&native_payload_string(payload, "delta")?);
        Ok(())
    }

    fn arguments_done(&mut self, payload: &Map<String, Value>) -> Result<(), ProviderFault> {
        let arguments = native_payload_string(payload, "arguments")?;
        let call = self.call_mut(payload)?;
        if call.arguments_done || call.arguments != arguments {
            return Err(native_tool_fault());
        }
        call.arguments_done = true;
        Ok(())
    }

    fn item_done(&mut self, payload: &Map<String, Value>) -> Result<ToolCall, ProviderFault> {
        let output_index = native_output_index(payload)?;
        let item = native_item(payload)?;
        let call = self
            .calls
            .get_mut(&output_index)
            .ok_or_else(native_tool_fault)?;
        if call.sealed
            || !call.arguments_done
            || item.get("status").and_then(Value::as_str) != Some("completed")
            || native_string(item, "id")? != call.item_id
            || native_string(item, "call_id")? != call.call_id
            || native_string(item, "name")? != call.name
            || native_string(item, "arguments")? != call.arguments
        {
            return Err(native_tool_fault());
        }
        call.sealed = true;
        ToolCall::new(&call.call_id, &call.name, &call.arguments).map_err(|_| native_tool_fault())
    }

    fn completed(&self, payload: &Map<String, Value>) -> Result<(), ProviderFault> {
        let output = payload
            .get("response")
            .and_then(|response| response.get("output"))
            .and_then(Value::as_array)
            .ok_or_else(native_tool_fault)?;
        let mut terminal_calls = 0_usize;
        let mut terminal_ids = std::collections::HashSet::new();
        let mut terminal_call_ids = std::collections::HashSet::new();
        for (ordinal, item) in output.iter().enumerate() {
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                continue;
            }
            let ordinal = u64::try_from(ordinal).map_err(|_| native_tool_fault())?;
            let call = self.calls.get(&ordinal).ok_or_else(native_tool_fault)?;
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(native_tool_fault)?;
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .ok_or_else(native_tool_fault)?;
            if !terminal_ids.insert(item_id) || !terminal_call_ids.insert(call_id) {
                return Err(native_tool_fault());
            }
            if !call.sealed
                || item.get("status").and_then(Value::as_str) != Some("completed")
                || item_id != call.item_id
                || call_id != call.call_id
                || item.get("name").and_then(Value::as_str) != Some(&call.name)
                || item.get("arguments").and_then(Value::as_str) != Some(&call.arguments)
            {
                return Err(native_tool_fault());
            }
            terminal_calls += 1;
        }
        if terminal_calls != self.calls.len() || self.calls.values().any(|call| !call.sealed) {
            return Err(native_tool_fault());
        }
        Ok(())
    }

    fn call_mut(
        &mut self,
        payload: &Map<String, Value>,
    ) -> Result<&mut NativeToolCallLifecycle, ProviderFault> {
        let output_index = native_output_index(payload)?;
        let item_id = native_payload_string(payload, "item_id")?;
        let call = self
            .calls
            .get_mut(&output_index)
            .ok_or_else(native_tool_fault)?;
        if call.item_id != item_id {
            return Err(native_tool_fault());
        }
        Ok(call)
    }
}

fn native_tool_fault() -> ProviderFault {
    ProviderFault::model_rejected("OpenAI function call lifecycle is invalid")
}

fn native_output_index(payload: &Map<String, Value>) -> Result<u64, ProviderFault> {
    payload
        .get("output_index")
        .and_then(Value::as_u64)
        .ok_or_else(native_tool_fault)
}

fn native_payload_string(
    payload: &Map<String, Value>,
    field: &str,
) -> Result<String, ProviderFault> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(native_tool_fault)
}

fn native_item(payload: &Map<String, Value>) -> Result<&Map<String, Value>, ProviderFault> {
    let item = payload
        .get("item")
        .and_then(Value::as_object)
        .ok_or_else(native_tool_fault)?;
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return Err(native_tool_fault());
    }
    Ok(item)
}

fn native_string(item: &Map<String, Value>, field: &str) -> Result<String, ProviderFault> {
    item.get(field)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(native_tool_fault)
}

fn native_function_call(payload: &Map<String, Value>) -> Option<Result<ToolCall, ProviderFault>> {
    let item = payload.get("item")?.as_object()?;
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return None;
    }
    Some(
        ToolCall::new(
            item.get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            item.get("name").and_then(Value::as_str).unwrap_or_default(),
            item.get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .map_err(|_| ProviderFault::model_rejected("OpenAI function call has an invalid shape")),
    )
}

fn has_native_function_call_completed(payload: &Map<String, Value>) -> bool {
    payload
        .get("response")
        .and_then(|response| response.get("output"))
        .and_then(Value::as_array)
        .is_some_and(|output| {
            output
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        })
}

#[cfg(all(test, feature = "legacy-provider-port"))]
#[allow(
    deprecated,
    reason = "this test verifies the legacy adapter rejects request-only prompt declarations"
)]
mod legacy_ephemeral_tests {
    use super::*;
    use crate::{
        component::execution::RenderedProjectionNode,
        pom::Document,
        pom_resolution::resolve_system_document,
        provider::codex_http_v1::CodexHttpV1Options,
        transcript::{CanonicalInputItem, ConversationRole},
    };

    #[tokio::test]
    async fn legacy_ephemeral_prompt_is_rejected_before_handoff() {
        let config =
            AsyncOpenAiTransportConfig::new("http://127.0.0.1:1/v1", "test-token").unwrap();
        let identity = ProviderIdentity::new("openai", "legacy-ephemeral", 1, "test").unwrap();
        let options = CodexHttpV1Options::new(
            crate::provider::ModelSpec::new("test-model", 272_000).unwrap(),
            None,
            None,
            None::<String>,
        )
        .unwrap();
        let mut provider = AsyncOpenAiResponsesProvider::try_new(
            config,
            identity,
            CodexHttpV1Encoder::new(options),
        )
        .unwrap();
        let prompt = CanonicalInputItem::message(
            ConversationRole::User,
            resolve_system_document(Document::from_raw_text("request-only-secret")),
        );
        let projection =
            RenderedProjection::from_nodes(vec![RenderedProjectionNode::new("root", vec![prompt])
                .with_repeat_items(vec![0])
                .with_ephemeral_items(vec![0])])
            .unwrap();

        let fault = match ProviderPort::execute(&mut provider, projection).await {
            Ok(_) => panic!("a legacy ephemeral declaration must be rejected"),
            Err(fault) => fault,
        };
        assert_eq!(fault.code(), ProviderFaultCode::RequestPreparation);
        assert!(provider.continuation.is_none());
        assert!(provider.artifact_binding.is_none());
        assert!(matches!(
            provider.execution_mode,
            ResponsesExecutionMode::Unclaimed
        ));
    }
}

#[cfg(all(test, feature = "legacy-provider-port"))]
mod terminal_precedence_tests {
    use super::*;
    use crate::provider::codex_http_v1::CodexHttpV1Options;

    #[test]
    fn terminal_output_limit_precedes_malformed_usage() {
        let mut continuation = None;
        let mut artifact_binding = None;
        let options = CodexHttpV1Options::new(
            crate::provider::ModelSpec::new("test-model", 272_000).unwrap(),
            None,
            None,
            None::<String>,
        )
        .unwrap();
        let tool_output_sink: Arc<dyn ToolOutputSink> =
            Arc::new(Mutex::new(ToolOutputStaging::default()));
        let mut state = OpenAiStreamState {
            stream: (),
            completed_output: None,
            continuation_slot: &mut continuation,
            artifact_binding_slot: &mut artifact_binding,
            response_completed: false,
            terminal_published: false,
            finished: false,
            last_sequence: None,
            output_ledger: OpenAiOutputLedger::default(),
            native_tools: NativeToolLedger::default(),
            output_text_bytes: 0,
            encoder: CodexHttpV1Encoder::new(options),
            sse_event_timeout: Some(Duration::from_secs(1)),
            max_sse_event_bytes: 1024,
            max_output_text_bytes: 8,
            max_serialized_request_body_bytes: 1024,
            tool_output_sink,
            response_usage_observer: None,
        };
        let payload = serde_json::json!({
            "response": {
                "usage": {
                    "input_tokens": -1,
                    "private_usage_note": "must-not-be-exposed"
                }
            }
        })
        .as_object()
        .cloned()
        .unwrap();
        let completed_output = CompletedOpenAiOutput {
            output_items: Vec::new(),
            wire_items: Vec::new(),
            final_text: "123456789".to_owned(),
            output_text_bytes: 9,
        };

        let fault = finish_accepted_response(&mut state, &payload, completed_output).unwrap_err();

        assert_eq!(fault.code(), ProviderFaultCode::OutputLimit);
        assert!(!format!("{fault:?}\n{fault}").contains("must-not-be-exposed"));
    }
}

#[cfg(test)]
mod native_tool_tests {
    use super::*;

    fn payload(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn added() -> Map<String, Value> {
        payload(serde_json::json!({
            "output_index": 0,
            "item": {"id": "item-1", "type": "function_call", "status": "in_progress", "call_id": "call-1", "name": "lookup", "arguments": ""}
        }))
    }

    #[test]
    fn native_tool_lifecycle_seals_only_after_matching_arguments_done() {
        let mut ledger = NativeToolLedger::default();
        ledger.added(&added()).unwrap();
        ledger
            .delta(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "delta": "{\"q\":"
            })))
            .unwrap();
        ledger
            .delta(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "delta": "\"x\"}"
            })))
            .unwrap();
        ledger
            .arguments_done(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "arguments": "{\"q\":\"x\"}"
            })))
            .unwrap();
        let call = ledger.item_done(&payload(serde_json::json!({
            "output_index": 0,
            "item": {"id": "item-1", "type": "function_call", "status": "completed", "call_id": "call-1", "name": "lookup", "arguments": "{\"q\":\"x\"}"}
        }))).unwrap();
        assert_eq!(call.call_id(), "call-1");
    }

    #[test]
    fn native_tool_lifecycle_accepts_omitted_initial_arguments() {
        let mut initial = added();
        initial
            .get_mut("item")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("arguments");
        let mut ledger = NativeToolLedger::default();
        ledger.added(&initial).unwrap();
        for delta in ["{\"q\":", "\"x\"}"] {
            ledger
                .delta(&payload(serde_json::json!({
                    "output_index": 0, "item_id": "item-1", "delta": delta
                })))
                .unwrap();
        }
        ledger
            .arguments_done(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "arguments": "{\"q\":\"x\"}"
            })))
            .unwrap();
        let completed = serde_json::json!({
            "id": "item-1", "type": "function_call", "status": "completed",
            "call_id": "call-1", "name": "lookup", "arguments": "{\"q\":\"x\"}"
        });
        let call = ledger
            .item_done(&payload(serde_json::json!({
                "output_index": 0, "item": completed.clone()
            })))
            .unwrap();
        assert_eq!(call.call_id(), "call-1");
        ledger
            .completed(&payload(serde_json::json!({
                "response": {"output": [completed]}
            })))
            .unwrap();
    }

    #[test]
    fn native_tool_added_rejects_invalid_explicit_arguments() {
        for arguments in [
            Value::Null,
            serde_json::json!(false),
            serde_json::json!(0),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!("{}"),
        ] {
            let mut initial = added();
            initial
                .get_mut("item")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("arguments".into(), arguments);
            let mut ledger = NativeToolLedger::default();
            assert!(ledger.added(&initial).is_err());
            assert!(ledger.calls.is_empty());
        }
    }

    #[test]
    fn native_tool_done_without_lifecycle_is_rejected() {
        let mut ledger = NativeToolLedger::default();
        assert!(ledger.item_done(&payload(serde_json::json!({
            "output_index": 0,
            "item": {"id": "item-1", "type": "function_call", "status": "completed", "call_id": "call-1", "name": "lookup", "arguments": "{}"}
        }))).is_err());
    }

    #[test]
    fn native_tool_terminal_output_must_match_the_lifecycle_ordinal() {
        let mut ledger = NativeToolLedger::default();
        ledger.added(&added()).unwrap();
        ledger
            .delta(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "delta": "{}"
            })))
            .unwrap();
        ledger
            .arguments_done(&payload(serde_json::json!({
                "output_index": 0, "item_id": "item-1", "arguments": "{}"
            })))
            .unwrap();
        ledger
            .item_done(&payload(serde_json::json!({
                "output_index": 0,
                "item": {"id": "item-1", "type": "function_call", "status": "completed", "call_id": "call-1", "name": "lookup", "arguments": "{}"}
            })))
            .unwrap();
        assert!(ledger
            .completed(&payload(serde_json::json!({
                "response": {"output": [
                    {"id": "message", "type": "message", "status": "completed", "role": "assistant", "content": []},
                    {"id": "item-1", "type": "function_call", "status": "completed", "call_id": "call-1", "name": "lookup", "arguments": "{}"}
                ]}
            })))
            .is_err());
    }

    #[test]
    #[cfg(feature = "legacy-provider-port")]
    fn provider_owned_tool_result_staging_rejects_duplicate_and_orphan_output() {
        let staging = Mutex::new(ToolOutputStaging::default());
        staging.register(3, "call-1").unwrap();
        let first = ToolCall::new("call-1", "lookup", "{}").unwrap();
        let orphan = ToolCall::new("call-2", "lookup", "{}").unwrap();
        assert!(staging.register(3, "replacement-call").is_err());
        assert!(staging.accept(3, first.output("ok")).is_ok());
        assert!(staging.accept(3, first.output("again")).is_err());
        assert!(staging.accept(4, orphan.output("orphan")).is_err());
    }

    #[test]
    #[cfg(feature = "legacy-provider-port")]
    fn tool_result_staging_consumes_only_an_exact_full_table_receipt() {
        let staging = Mutex::new(ToolOutputStaging::default());
        let first = ToolCall::new("call-1", "first", "{}").unwrap();
        let second = ToolCall::new("call-2", "second", "{}").unwrap();
        staging.register(3, "call-1").unwrap();
        staging.register(7, "call-2").unwrap();
        let first_output = first.output("first-result");
        let second_output = second.output("second-result");
        staging.accept(3, first_output.clone()).unwrap();
        staging.accept(7, second_output.clone()).unwrap();

        assert!(staging
            .lock()
            .unwrap()
            .consume(&[(3, first_output.clone())])
            .is_err());
        assert_eq!(
            staging.lock().unwrap().ready().unwrap(),
            vec![(3, first_output.clone()), (7, second_output.clone())],
            "a subset receipt must not partially consume the staging table"
        );

        let extra = ToolCall::new("call-extra", "extra", "{}").unwrap();
        assert!(staging
            .lock()
            .unwrap()
            .consume(&[
                (3, first_output.clone()),
                (7, second_output.clone()),
                (9, extra.output("extra-result")),
            ])
            .is_err());
        assert_eq!(
            staging.lock().unwrap().ready().unwrap(),
            vec![(3, first_output), (7, second_output)],
            "an extra receipt entry must not consume the valid staged outputs"
        );
    }
}

#[derive(Deserialize)]
struct OpenAiWireEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(flatten)]
    payload: Map<String, Value>,
}

/// Sanitized OpenAI transport configuration or initialization failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AsyncOpenAiConfigError {
    #[error("invalid OpenAI API base: {message}")]
    InvalidApiBase { message: String },
    #[error("OpenAI API key must be non-empty")]
    EmptyApiKey,
    #[error("OpenAI API key must contain only printable ASCII characters")]
    InvalidApiKey,
    #[error("OpenAI transport timeout {name} must be non-zero")]
    InvalidTimeout { name: &'static str },
    #[error("OpenAI response limit {name} must be non-zero")]
    InvalidResponseLimit { name: &'static str },
    #[error("OpenAI Responses serialized outbound request body limit must be non-zero")]
    InvalidSerializedRequestBodyLimit,
    #[error("OpenAI Responses Frame profile is invalid")]
    InvalidResponsesFrameProfile,
    #[error("OpenAI Responses target identity space is exhausted")]
    ResponsesTargetIdentityExhausted,
    #[error("OpenAI transport initialization failed")]
    TransportInitialization,
    #[error(
        "OpenAI prompt cache comparison response ID must be non-empty and contain no control characters"
    )]
    InvalidPromptCacheComparisonResponseId,
}

#[cfg(test)]
mod responses_frame_profile_tests {
    use super::*;
    use crate::component::execution::reaction::{
        ReactionPortFaultCode, ReactionPortFaultKind, ReactionPortFaultReason, TargetContinuity,
    };
    use crate::provider::codex_http_v1::CodexHttpV1Options;

    fn config() -> AsyncOpenAiTransportConfig {
        AsyncOpenAiTransportConfig::new("http://127.0.0.1:1/v1", "test-token").unwrap()
    }

    fn provider(config: AsyncOpenAiTransportConfig) -> AsyncOpenAiResponsesProvider {
        provider_for_model(config, "gpt-5.4", 272_000)
    }

    fn provider_for_model(
        config: AsyncOpenAiTransportConfig,
        model: &str,
        context_window_tokens: u64,
    ) -> AsyncOpenAiResponsesProvider {
        let identity =
            ProviderIdentity::new("openai", "codex-http-v1", 1, "frame-profile-test").unwrap();
        let options = CodexHttpV1Options::new(
            crate::provider::ModelSpec::new(model, context_window_tokens).unwrap(),
            None,
            None,
            None::<String>,
        )
        .unwrap();
        AsyncOpenAiResponsesProvider::try_new(config, identity, CodexHttpV1Encoder::new(options))
            .unwrap()
    }

    fn assert_invalid(constraints: FrameConstraints) {
        let error = match config().with_responses_frame_limits(
            constraints.max_frame_bytes,
            constraints.max_component_bytes,
            constraints.reserved_output_tokens,
        ) {
            Ok(_) => panic!("invalid Responses Frame constraints were accepted"),
            Err(error) => error,
        };
        assert_eq!(error, AsyncOpenAiConfigError::InvalidResponsesFrameProfile);
    }

    #[test]
    fn responses_target_declares_explicit_capacity_and_default_byte_limits() {
        let provider = provider(config());
        let declaration = provider.reaction_target.declaration().unwrap();

        assert_eq!(
            declaration.profile().constraints,
            FrameConstraints {
                max_frame_bytes: 16 * 1024 * 1024,
                max_component_bytes: 4 * 1024 * 1024,
                context_window: ContextWindow::Tokens(NonZeroU64::new(272_000).unwrap()),
                reserved_output_tokens: None,
            }
        );
        assert!(declaration.profile().capabilities.supports_semantic_delta());
        assert!(matches!(
            declaration.continuity(),
            TargetContinuity::FullRequired { epoch }
                if *epoch == TargetEpoch::new(NonZeroU64::MIN)
        ));
    }

    #[test]
    fn responses_target_retains_custom_frame_constraints() {
        let constraints = FrameConstraints {
            max_frame_bytes: 32 * 1024,
            max_component_bytes: 8 * 1024,
            context_window: ContextWindow::Tokens(std::num::NonZeroU64::new(128_000).unwrap()),
            reserved_output_tokens: Some(8_192),
        };
        let provider = provider_for_model(
            config()
                .with_responses_frame_limits(
                    constraints.max_frame_bytes,
                    constraints.max_component_bytes,
                    constraints.reserved_output_tokens,
                )
                .unwrap(),
            "test-model",
            128_000,
        );

        assert_eq!(
            provider
                .reaction_target
                .declaration()
                .unwrap()
                .profile()
                .constraints,
            constraints
        );
    }

    #[test]
    fn every_model_uses_the_explicit_window_for_declaration_and_compaction() {
        for model in ["gpt-6-astra", "gpt-daybreak-red-latest", "custom-model"] {
            for (window, threshold) in [(64_000, 57_600), (128_000, 115_200), (1_000_000, 900_000)]
            {
                let config =
                    AsyncOpenAiTransportConfig::new("http://127.0.0.1:1/v1", "test-token").unwrap();
                let provider = provider_for_model(config, model, window);
                let declaration = provider.reaction_target.declaration().unwrap();
                let constraints = &declaration.profile().constraints;
                assert_eq!(constraints.context_window.tokens().unwrap().get(), window);
                let context = CompactionContext {
                    requested_context: None,
                    provider_context: ContextEstimate::from_bytes(0),
                    compactable_context: ContextEstimate::from_bytes(0),
                    context_window_tokens: constraints.context_window.tokens().unwrap(),
                    reserved_output_tokens: constraints.reserved_output_tokens,
                };
                assert_eq!(
                    TokenThresholdPolicy::default().threshold_tokens(&context),
                    threshold
                );
                assert!(provider.parallel_compaction_monitor().is_some());
            }
        }
    }

    #[test]
    fn responses_frame_limits_reject_invalid_delivery_budgets() {
        let valid = FrameConstraints {
            max_frame_bytes: 1_024,
            max_component_bytes: 256,
            context_window: ContextWindow::Tokens(std::num::NonZeroU64::new(4_096).unwrap()),
            reserved_output_tokens: Some(512),
        };

        assert_invalid(FrameConstraints {
            max_frame_bytes: 0,
            ..valid.clone()
        });
        assert_invalid(FrameConstraints {
            max_component_bytes: 0,
            ..valid.clone()
        });
        assert_invalid(FrameConstraints {
            reserved_output_tokens: Some(0),
            ..valid.clone()
        });
        assert_invalid(FrameConstraints {
            max_frame_bytes: 255,
            ..valid.clone()
        });
        assert_invalid(FrameConstraints {
            max_frame_bytes: 64,
            max_component_bytes: 64,
            ..valid
        });
    }

    #[test]
    fn responses_target_declaration_is_idempotent() {
        let provider = provider(config());

        assert_eq!(
            provider.reaction_target.declaration().unwrap(),
            provider.reaction_target.declaration().unwrap()
        );
    }

    #[test]
    fn responses_provider_instances_have_distinct_target_identities() {
        let first = provider(config());
        let second = provider(config());

        assert_ne!(
            first.reaction_target.declaration().unwrap().identity(),
            second.reaction_target.declaration().unwrap().identity()
        );
    }

    #[test]
    fn accepted_continuity_preserves_the_mount_stable_profile() {
        let mut provider = provider(config());
        let initial = provider.reaction_target.declaration().unwrap();
        let revision = FrameRevision::new(
            NonZeroU128::new(9).unwrap(),
            initial.identity(),
            initial.continuity().epoch(),
            NonZeroU64::MIN,
        );

        provider.reaction_target.accept(revision);
        let accepted = provider.reaction_target.declaration().unwrap();

        assert_eq!(accepted.profile(), initial.profile());
        assert!(matches!(
            accepted.continuity(),
            TargetContinuity::Accepted {
                revision: accepted_revision,
                ..
            } if *accepted_revision == revision
        ));
    }

    #[test]
    fn exhausted_epoch_becomes_a_stable_terminal_declaration_fault() {
        let mut provider = provider(config());
        provider.reaction_target.epoch = TargetEpoch::new(NonZeroU64::new(u64::MAX).unwrap());

        provider.reaction_target.lose_continuity();

        for _ in 0..2 {
            let fault = provider.reaction_target.declaration().unwrap_err();
            assert_eq!(fault.kind(), ReactionPortFaultKind::Terminal);
            assert_eq!(fault.code(), ReactionPortFaultCode::Internal);
            assert_eq!(fault.reason(), ReactionPortFaultReason::Declaration);
        }
    }
}
