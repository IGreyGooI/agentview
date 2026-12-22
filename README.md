# agentview

`agentview` builds user interfaces for LLMs. The model observes application state,
attempts actions, receives feedback, and uses that feedback to act again. Its
Component runtime renders typed application state into provider-neutral Frames
and admits ordered model facts back into application-owned state.

Interactivity is a primary design requirement. The application makes current state
and available actions discoverable, exposes what each action actually did, and
presents the updated view so the model can choose its next step. Feedback covers
successful actions, ongoing work, and mistakes throughout the interaction.

The Prompt Object Model (POM) is not XML. Its rendered prompt is a view for the
LLM: text and attributes receive no XML or Markdown escaping, including text in
explicit Markdown nodes, and code must not parse the result. Consume
typed POM and structured projections directly. Unit tests verify structure,
state, and behavior; they must not verify prompt rendering. See the
[POM contract](docs/semantic-agent-view.md) for the authoring boundary.

Coding agents: start with [HELP.md](HELP.md) for the interaction model, business
POM and diff authoring, native tools, adjacent projection snapshots, and focused
verification.

For command feedback, complete declarations, and delivery deduplication, see the
[implementation guide](docs/command-feedback-delivery.md) and its
[runnable examples with captured I/O](docs/examples/command-feedback/README.md).

## Runtime Boundary

One `Application<P>` owns one logical target session:

```text
external owner
  | mount / inspect / run / shutdown
  v
Application<P>
  |-- mounted Component tree and retained Signal state
  |-- private FrameSession
  |     canonical history, projection/diff baseline, staged inputs
  |-- Component task supervisor and coalesced reaction requests
  `-- one fixed P: ReactionPort
          Frame -> Provider, Skill, or Plugin target
          ordered ProviderFact stream -> canonical admission -> handlers
```

`Application::run()` is the default fixed driver. An integration that needs
manual scheduling can call `react()?` to start an owned reaction and receive its handle. Mounting,
reading state, writing a `Signal`, completing a Component task, or requesting
driver attention does not render another projection or submit a Frame by
itself.

The public lifecycle is:

1. `Application::mount` declares the fixed target, mounts an ordinary Component
   root, and commits its initial complete projection. It does not submit.
2. `current_projection()` returns a read-only view of the latest committed,
   complete Component projection, its revision, and whether newer Component
   state is waiting to be reconciled.
3. `run().await` is the default fixed driver. It repeatedly runs Component
   preparation and reactions until normal exit returns an `ExitReason`, or the
   first `ApplicationFault` occurs. It does not clean up business resources or
   call `shutdown()`.
4. `react()?` starts one owned operation and returns a cloneable `Reaction` with `id()`,
   `kind()`, `interrupt()`, and direct `await`. Awaiting yields `ReactionOutcome::Completed`,
   `Interrupted`, or `Exited(reason)`. Idle admission is Main; while Main is active,
   another admission is Temporary from a completed checkpoint with separate model history.
   Dropping the handle or waiter does not cancel the operation.
5. `wait_for_reaction_request().await` and `take_reaction_request()` optionally
   let a driver consume coalesced Component demand. They do not call `react()`.
6. `shutdown().await` consumes the `Application`, fences the mount, and drains
   Component-owned tasks.

## Component Authoring

Import the Component authoring surface from the prelude. Retained business
state lives in `Signal<T>`, and provider facts are handled declaratively with
`use_provider_event_handler`:

```rust,ignore
use agentview::component::{
    execution::{Application, ApplicationFault, DebugProviderPort},
    prelude::*,
};

#[derive(Clone)]
struct AppProps {
    task: String,
}

#[component]
fn application_root(props: AppProps) -> Component {
    let answer = use_signal(String::new);
    let answer_for_events = answer.clone();

    use_provider_event_handler(ProviderEvent::TEXT, move |_context, event| {
        let answer = answer_for_events.clone();
        async move {
            if let TextTurnEvent::TextComplete(text) = event {
                answer.set(text)?;
            }
            Ok::<(), SignalAccessError>(())
        }
    });

    let current_answer = answer.with(Clone::clone).expect("mounted Signal");
    let task = props.task;
    view! {
        #[system_once]
        policy { "Answer the current task." }
        task { "{task}" }
        answer { "{current_answer}" }
    }
}

async fn run() -> Result<(), ApplicationFault> {
    let props = AppProps {
        task: "Summarize the release.".to_owned(),
    };
    let (port, capture) = DebugProviderPort::new();
    let mut application = Application::mount(
        move || application_root(props.clone()),
        port,
    )?;

    assert!(!application.current_projection().is_dirty());
    assert!(application.react(false)?.await?.is_continue());
    assert_eq!(capture.frame_snapshots().len(), 1);
    application.shutdown().await
}
```

The Debug port makes this lifecycle credential-free. This example deliberately
uses the manual single-step interface to inspect one Frame. A fixed application
instead retains the result from `run()`, cleans up its business resources, then
consumes the Application:

```rust,ignore
let drive_result = application.run().await;
// Stop and acknowledge application-owned business resources here.
let shutdown_result = application.shutdown().await;
let _reason = drive_result?;
shutdown_result?;
```

For text admission and state publication, see
[`signal_reaction`](examples/signal_reaction.rs).

### Exporting A Prompt Without Model History

`RenderedProjection::render_prompt()` returns a `String` containing the complete current view for
an external model with empty history:

```rust,ignore
let prompt: String = host.render()?.projection().render_prompt()?;
```

The export includes current System instructions, ordinary POM, tool records declared in the
projection, native tool names/descriptions/schemas/strict flags, and current ephemeral context last.
It only reads the projection; it does not submit a Frame, call a model, or execute an action.
For an Application, `current_projection().render_prompt()` reads the latest committed snapshot,
which may be dirty. Explicitly call `prepare().await` and handle normal exit when fresh preparation
is required.

[`export_prompt`](examples/export_prompt.rs) prints a tiny Component's prompt without credentials
or a model SDK. The caller can pass that String to its own decision API:

```bash
cargo run --no-default-features --example export_prompt
```

See [HELP.md: Export a Prompt Without Model History](HELP.md#export-a-prompt-without-model-history)
for contents, freshness, and response handling.

### Preparation Before Model Work

Use `use_preparation` for work required before the next Frame: waiting for an
inbox item, loading account data, or checking a business prerequisite. The outer
owner only calls `application.run().await`; Components own readiness and call
`use_application_exit` when their work is complete.

[`support_preparation`](examples/support_preparation.rs) processes a support
inbox with real asynchronous channel and JSON file reads. It waits for a ticket,
loads its account in a newly mounted child Component, and loads a session policy
in another Component. No Frame is submitted until every preparation succeeds.
Normal reaction completion stores a reply draft; closing the drained inbox
ends the application without an extra model request.

The runnable support example uses the live OpenAI Responses provider. Its
deterministic provider fixtures live under `tests/examples`; see [the
walkthrough](docs/preparation-examples.md) for the data flow, caching, retry
behavior, and how these boundaries map to services.

### Forking An Application

`parent.fork_to(root, target).await` creates an independent `Application<Q>` from an explicit owned
business snapshot on any new `ReactionPort`. The target's type, model and profile may differ. It must
have a distinct fresh identity and declare `FullRequired`; the child's first Frame carries its current
view. It starts with empty model history. The source port and staged tool results stay untouched.

```rust,ignore
let snapshot = export_business_snapshot();
let mut child = parent
    .fork_to(move || restored_root(snapshot.clone()), new_port)
    .await?;
```

The source runtime must be healthy and not exiting. Snapshot consistency is the application's
responsibility. Child Signals, tasks, exit, demand and FrameSession are independent; its driver runs
preparation and submits only when explicitly called. `fork_to_with_commands(root, target, input)`
supplies a separate command inbox. Each owner completes its own shutdown.

[`application_fork_to`](examples/application_fork_to.rs) uses different Rust port types with Debug
backends to record the child's first Full and empty replay, without credentials or model actions:

```bash
cargo run --no-default-features --example application_fork_to
```

For a `ForkableReactionPort`, `parent.fork(root).await` creates an independent
Application with the shared conversation history and matching provider context.
The native Responses port supports it. Capture an owned business snapshot in the
new root so it creates its own Signals and handlers:

```rust,ignore
let snapshot = exported.lock().unwrap().clone();
let mut child = parent.fork(move || restored_root(snapshot.clone())).await?;
let parent_reaction = parent.react(false)?;
let child_reaction = child.react(false)?;
let (parent_turn, child_turn) = tokio::join!(
    async { parent_reaction.await },
    async { child_reaction.await },
);
let (parent_cleanup, child_cleanup) = tokio::join!(parent.shutdown(), child.shutdown());
parent_turn?;
child_turn?;
parent_cleanup?;
child_cleanup?;
```

The history-preserving `fork` requires closed tool calls and empty staged results, plus no source
exit, pending command, mount retirement, or streaming recovery. A completed tool may
still need the source's next Frame to deliver its result before forking. The
child explicitly declares System and current ephemeral context; historical raw
ephemeral prompts are excluded. `fork_with_commands(root, input)` accepts a new
command inbox. Each owner has its own driver, exit, and shutdown; exchange results
through business state and deliver them in the receiving model's next Frame.

[`application_fork`](examples/application_fork.rs) is an offline demonstration of
the actual Responses port against a deterministic local SSE fixture. The parent
observes child progress while its comparison is pending, receives the completed
report, accepts the cheaper plan, and receives the action feedback. No API
credentials or live model requests are needed:

```bash
cargo run --no-default-features --example application_fork
cargo test --no-default-features --example application_fork
```

See [HELP.md: Forking an Application](HELP.md#forking-an-application) for the
snapshot and lifecycle contract.

Component action/event callbacks receive `EventContext` before their business arguments:
`|context, args|`, or `|context|` when no input is needed. The runtime supplies the source
Application, reaction, submitted Frame, and event identity without adding model input fields.
Move or clone this context into asynchronous work and retain it with business feedback.
`use_application_id()` identifies the Application receiving the current view, so a shared
Component can select feedback while preserving its original source. See
[HELP.md: Event Sources](HELP.md#event-sources-and-shared-business-state).

[Asynchronous Reaction handles](docs/parallel-reactions-design.md) support dynamic `Main` and
`Temporary` reactions within one Application and Component tree. `EventContext::reaction_kind()`
preserves the handle's history classification through callbacks and asynchronous feedback.
A settled Temporary can continue its own context through `branch.react()?`; Main advances through
`app.react(false)?`. Use `app.react(true)?` to require a new Temporary even while Main is idle;
this preserves Main history and provider cache, and rejects admission without a usable checkpoint.
Native Responses supports isolated temporary history, including fixed stored-parent
references with `store:false` when Ark caching is enabled.
Run `cargo run --no-default-features --example parallel_reactions` for an
[offline interaction](examples/parallel_reactions.rs) with temporary tool feedback and targeted interruption.

### Business History

Render complete business state as typed POM. Ordinary output compares with the
previous successfully submitted complete projection, so A -> B -> A sends each
change. User/developer XML disappearance emits removal POM; deletion of other
item types is ignored. Use `#[diff(slot = "state")]` to
declare a stable diff boundary, `#[view(diff)]` for changing fields, and
`#[view(diff(append))]` for growing business records. The Frame compiler selects
complete values, supported deltas, or omission from its retained baseline.

Declare native tools with `#[tool]` and mount them using `NativeToolCall::new(add)`.
The tool name is always the Rust function name; name overrides are rejected.
Each tool Component declares all calls and results from its latest two tool
interaction rounds, also retaining pending rounds. The runtime merges those
records into canonical conversation history without
resubmitting them on re-render. The port owns provider encoding, history compaction,
and private session state. Raw handlers can still use `NativeToolCall::named(...).on_call(...)`.

See [HELP.md: Business History](HELP.md#business-history) for code, delta
requirements, native tool usage, and adjacent snapshot rules.

### Structured Decisions

`Decision { name, question, on_result }` declares a typed question over the state displayed
by ordinary Components in the same Frame. `Noul`, `Choice`, and `Score` determine their
answer types. Several Decisions share one model request and receive separate outcomes;
one question's refusal or invalid answer does not erase other valid results. The same
Components work with ordinary Responses and native System1Provider.

Native System 1 uses the Decisions/System One JSON API and declares only decision capability;
native/XML actions and text-delta subscriptions are rejected before HTTP. Ordinary Responses
retains its native/XML behavior. `system1::judge(provider, state, question)` is a single-question
wrapper that renders an ordinary root view, drives one independent Application reaction, and
awaits shutdown before returning. No confirmation call is scheduled. See
[typed questions, events, and capabilities](docs/system1.md).

### Streaming XML

Use `StreamingXml::tag` when a Component only needs lifecycle events for one
tag from the provider text stream. The subscription is prompt-free: it does not
render instructions or example XML into the Component projection.

```rust,ignore
StreamingXml::tag("speak")
    .on_open(handle_open)
    .on_stream(handle_cumulative_content)
    .on_complete(handle_complete)
    .on_invalid(handle_invalid)
```

Use `XmlStreamingToolCall::new::<Channels>(...)` for a strict typed streaming
attempt. One contract declares every top-level action element that shares state,
cardinality, and one final decision; it owns an independent parser for each
provider reaction. Separate contracts may independently parse the same selected
provider text. The legacy `XmlStreamingToolCall::contract` and `StreamingXml`
surfaces remain parser-hub compatibility APIs.

Strict XML validation records model mistakes as diagnostics and permits later
valid elements to be processed. A diagnostic does not automatically reject the
whole attempt. The application owns acceptance and renders feedback, including
for partially accepted output. See [HELP.md: Streaming XML Feedback](HELP.md#streaming-xml-feedback)
for the unknown-tag example and feedback flow.

## Frame And Reaction Semantics

Components remain provider-neutral and render complete state. `#[diff]` marks
semantic regions, but it does not make Components produce patches. The private
Frame compiler owns reconciliation, the accepted diff baseline, canonical
history, budget checks, and Full versus `DeltaFrom` selection.

A `ReactionPort` declares stable target identity, continuity, profile, and
limits, then accepts one exact move-only `Frame`:

```rust,ignore
#[async_trait]
pub trait ReactionPort: Send {
    fn declare(&mut self) -> Result<TargetDeclaration, ReactionPortFault>;

    async fn submit<'a>(
        &'a mut self,
        frame: Frame,
    ) -> Result<ProviderFactStream<'a>, SubmitFault>;
}
```

Every port explicitly declares `FrameConstraints.context_window`. Model providers
use `ContextWindow::Tokens(NonZeroU64)`; targets such as Debug and External use
`ContextWindow::NotApplicable`. The capacity remains stable for the mount.
`agentview::provider::ModelSpec` binds a model identifier to its required effective
context window. Request options take that validated description:

```rust,ignore
let transport = AsyncOpenAiTransportConfig::new(api_base, api_key)?;
let model = ModelSpec::new(model_id, 128_000)?;
let options = CodexHttpV1Options::new(model, None, None, None::<String>)?;
let provider = AsyncOpenAiResponsesProvider::try_new(
    transport,
    identity,
    CodexHttpV1Encoder::new(options),
)?;
```

Omitting the window or passing a bare name to request options is a compile error.
An empty identifier or zero capacity is a `ModelSpecError`. Model
names never fill in a default capacity. Use the actual capacity of your deployment.
`options.model()` exposes the same immutable model description; temperature,
reasoning and request output limits remain request options.
Transport configuration is independent of the model and cannot override its window.
The window is local metadata and is not sent in the HTTP body.
The default transport retains its 300-second total request deadline.
`with_timeouts(connect, request, read)` sets an explicit total deadline.
For generation bounded only by connection establishment and network inactivity, use
`with_stream_timeouts(connect, read)` instead. It removes the total deadline;
incoming bytes, including partial SSE events and heartbeat comments, reset the idle
read budget even when no complete model event is available yet.
Requests and background compaction use that same declared window for their byte/4
token estimates. See [compaction configuration](docs/parallel-compaction-design.md).
All compaction is local: AgentView manages history replacement, and summaries use
ordinary inference with the current model and reasoning configuration. No server
compaction API or extension is enabled. See [design constraints](design.md).

For Volcano Engine Ark's native Responses endpoint, enable explicit session caching
in the request options before constructing the provider:

```rust,ignore
let options = CodexHttpV1Options::new(model, None, None, None::<String>)?
    .with_ark_caching(true);
```

This option defaults to `false` and is supported by the native port; the legacy
provider port rejects it. When enabled, eligible foreground requests send
`store: true` and `caching: {"type": "enabled"}`. After a validated completed
response, the next compatible Delta sends its `previous_response_id` and only
new input. System instructions become an initial `system` input message because
Ark caching requires an empty `instructions` field. Tools and tool selection
settings are sent when starting the chain and inherited while continuing it;
continued requests omit `tools`, `tool_choice`, and `parallel_tool_calls`.
Changing the tool catalog or parallel call setting starts a new chain.
Full Frames, context reset, a fork's first Frame, and installed local
compaction also start a new chain with the retained input. Context limits and
compaction thresholds still count the complete effective context.

A request containing ephemeral prompts uses full replay with `store: false` and
without caching, so those prompts never enter a retained server session. The
next eligible request starts a new chain. Background and forced summary requests
also keep `store: false` and do not use the foreground cache.

Ark requires the model's **Inference (caching) pricing** capability to be enabled
in [Open Management](https://ark.volcengine.com/region:cn-beijing/openManagement).
Otherwise requests fail with `403 AccessDenied.CacheService`. Explicit caching
incurs cache storage charges in addition to model inference charges; see
[Ark context caching](https://docs.volcengine.com/docs/ark/context-cache?lang=zh).
Use the response usage observer's `cached_tokens()` to inspect cache hits; the
first request in a new chain normally reports zero. Expired response cursors
start a new chain. If Ark reports `InvalidParameter.PreviousResponseNotFound`,
the port reports a retryable fault and requires Full replay on the next reaction.

The port checks the Frame handoff precondition at the crossing poll. A
successful submit handoff commits the Application's outbound canonical input,
Frame revision, and diff baseline synchronously before any returned fact is
observed. Provider facts are validated in stream order, and their canonical
effects are admitted before matching Component handlers run. Handler failure
does not roll back facts that were already admitted.

Provider wire continuation, response identifiers, prompt-cache artifacts,
wire compaction, HTTP payloads, and tokenizer limits remain private to the
port. A port cannot mutate shared canonical history or the retained Component
projection. The public providers include native Responses, Qwen Realtime
(text and Smart Turn v2 voice), Debug, and External `ReactionPort`
implementations. OpenAI integrations use the Responses API; Chat Completions is
retained as a private compatibility implementation.

### Realtime Voice Steer And Interruption (Qwen Smart Turn v2)

`QwenRealtimeVoiceApplication::mount(root, provider)` runs a persistent voice
WebSocket driven by Component state and exposes `QwenRealtimeVoiceInput` and
`QwenRealtimeMediaEvents`. Components update `Signal` state (for example inside
`#[developer(ephemeral, repeat)]`) and coordinate delivery via
`use_frame_refresh()`:

- **Silent refresh**: `refresh.request().await` (`input.refresh_context().await`)
  delivers updated context at the next idle boundary without starting a reply.
- **Steer after current reply**: `refresh.request_and_respond(correlation, instruction).await`
  (`input.refresh_context_and_respond*`) waits for the current reply to finish,
  refreshes context, and triggers one follow-up reply.
- **Interrupt active reply**: `refresh.interrupt_and_respond(response_id, instruction).await`
  (`input.replace_context_response`) targets `refresh.active_response_id()?`.
  `input.submit_text*` likewise interrupts an active reply with formal user text.
  Both probe `response.cancel` first; when Qwen Smart Turn v2 rejects
  `response.cancel` on a voice auto-reply, AgentView falls back automatically to
  direct Frame refresh + `conversation.item.create` + `response.create`
  preemption while no newer user turn has intervened.

When Qwen preempts an open reply directly with a new `response.created` (without
emitting `response.done` for the old reply), AgentView keeps the WebSocket live,
synthesizes `ResponseEnded { response_id: old_id, status: Cancelled }` before
`ResponseStarted` for the new reply, and observes and ignores late trailing
chunks for retired responses (`agentview.response_preempted`,
`agentview.stale_response_event_ignored`). See [HELP.md](HELP.md#realtime-voice-steer-interrupt-and-text-preemption),
[docs/engine.md](docs/engine.md), and [examples/README.md](examples/README.md#qwen-realtime).

## Live Examples

The live examples below use the OpenAI Responses API, so `cargo run` makes
token-bearing requests. Set `OPENAI_API_KEY` in the environment or `.env`.
`AGENTVIEW_MODEL` defaults to `gpt-5.6-terra`; `OPENAI_BASE_URL` defaults to
`https://api.openai.com/v1`.
`AGENTVIEW_CONTEXT_WINDOW_TOKENS` is required for every model, including the
default model. Set it to the effective token capacity of your deployment.

When present, `.env` entries override existing values with the same name,
including Cargo-injected certificate defaults. Without `.env`, the examples use
the launching process environment unchanged.

Live examples use configured real credentials and demonstrate end-to-end behavior;
their deterministic test implementations and fixtures live under `tests/`.
The offline `application_fork` demonstration uses its local SSE fixture under
`examples/support/` for both its executable and example test.

`OPENAI_BASE_URL` is the versioned API base and must end in `/v1`; do not set
it to a `/responses` endpoint. For a gateway with a custom TLS certificate,
point `SSL_CERT_FILE` at its CA bundle:

```dotenv
OPENAI_BASE_URL=https://gateway.example/v1
SSL_CERT_FILE=/path/to/gateway-ca.crt
```

For the configured Lazycat gateway, use this base URL and the CA path visible
to the process. In a container:

```dotenv
OPENAI_BASE_URL=https://10.8.8.139:4000/v1
SSL_CERT_FILE=/opt/bootstrap/pki/lazycat-ai-gateway-ca.crt
```

On the host:

```dotenv
OPENAI_BASE_URL=https://10.8.8.139:4000/v1
SSL_CERT_FILE=/srv/xiaohei-agent/assets/pki/lazycat-ai-gateway-ca.crt
```

### Hello World

[`hello_world`](examples/hello_world.rs) runs one agent reaction, prints the
model's greeting, and exits:

```bash
cargo run --no-default-features --example hello_world
```

The other live examples use the same environment:

```bash
cargo run --no-default-features --example component_composition
cargo run --no-default-features --example frame_agent
cargo run --no-default-features --example frame_skill
cargo run --no-default-features --example frame_plugin
cargo run --no-default-features --example signal_reaction
cargo run --no-default-features --example native_tool
cargo run --no-default-features --example debug_prompt
cargo run --no-default-features --example support_preparation
```

The examples start from Component roots and cover composition plus different
driver behavior over the same runtime:

- [`component_composition`](examples/component_composition.rs): several
  business Components contribute ordered canonical input to one root.
- [`frame_agent`](examples/frame_agent.rs): a minimal `run()` loop; the Component
  publishes new state after the first reaction and exits after the second.
- [`frame_skill`](examples/frame_skill.rs): a typed command updates state, then
  `ExternalApplication::observe()` provides the explicit exchange.
- [`frame_plugin`](examples/frame_plugin.rs): one `ExternalApplication` per
  parent, driven by `observe()` and `act()` with independent session continuity
  and cleanup of every owner. Low-level ingress checks stay in tests.
- [`signal_reaction`](examples/signal_reaction.rs): native text facts update a
  Signal; `run()` submits the updated review state on the next Frame before the
  Component exits.
- [`native_tool`](examples/native_tool.rs): the live model calls `#[tool] add`
  mounted with `NativeToolCall::new(add)`, then receives the result and answers `42`.
- [`debug_prompt`](examples/debug_prompt.rs): a two-turn native-tool exchange
  that prints and saves complete Component projections alongside the exact
  Responses JSON body handed to transport for both turns. It includes System,
  Developer, User, tool call, and tool result input for inspecting continuation.
- [`support_preparation`](examples/support_preparation.rs): inbox waiting,
  account and policy loading, reply drafts, and normal queue-drained exit using
  `use_preparation` and `run()`.

### Debugging Exact Requests

[`debug_prompt`](examples/debug_prompt.rs) captures rendered Component projections
and exact provider requests by default:

```bash
cargo run --no-default-features --example debug_prompt
```

Before each reaction, the example runs `Application::prepare()` and exports
`current_projection()`. Each handed-off request is also captured. Both are
printed to stderr and written below a unique run directory:

```text
target/agentview-debug/run-<timestamp>-<pid>-<attempt>/0001/projection.json
target/agentview-debug/run-<timestamp>-<pid>-<attempt>/0001/projection.txt
target/agentview-debug/run-<timestamp>-<pid>-<attempt>/0001/request.json
target/agentview-debug/run-<timestamp>-<pid>-<attempt>/0001/prompt.txt
```

`projection.json` contains the committed Component nodes, typed POM items, diff
markers, native tool definitions, and projection revision/readiness metadata.
`projection.txt` shows the same nodes as model-facing prompt text produced by
`render_pom_document`. POM is not XML: its text and attributes receive no XML or
Markdown escaping, including text in explicit Markdown nodes, and it does not promise
valid XML. Rendered prompts must not be parsed by
code; use the typed projection or `projection.json` for structured inspection.
Its scope is `current_component_requirements`: the complete
content the Components currently require the model to receive. Earlier states,
messages, and tool interactions may still be present in retained context after
they leave this declaration. A projection is not an inventory of model knowledge.

The first projection declares `task_state=awaiting_tool`; the second declares
`task_state=answer_ready` and includes the native tool call and its result.
The second request still contains the earlier state in its history, followed by
the update. Compare `0002/projection.txt` with `0002/prompt.txt` to inspect both.

These are read-only snapshots after explicit preparation, not an atomic
submission hook: Components with background updates can change before `react()`.
`react()` runs its own preparation pass, so preparation callbacks can run again
and its projection revision can differ from the inspected snapshot. This example
has no preparation callbacks or concurrent state writers between those steps.

`request.json` is the exact body supplied to the Responses HTTP transport,
including the provider's retained context and this turn's encoded input.
`prompt.txt` renders its system instructions, role messages, function calls,
function results, tools, and any unknown input item as JSON. The capture event
means the provider accepted the Frame and polled transport; it does not mean
the HTTP server received or successfully processed the request. The body has
prompt data but no HTTP authentication headers. It records outbound context,
not the model's internal knowledge or a guarantee that it remembers every item.

Reuse [`prompt_debug.rs`](examples/support/prompt_debug.rs) by creating
`PromptDebugCapture`, attaching `capture.observer()` with
`with_request_observer`, then calling `capture.finish().await` after
`Application::shutdown()` drops the provider and lets the writer drain.

## Deterministic Tests

The live examples' deterministic test implementations and fixtures live under
`tests/`. The offline `application_fork` demonstration uses its local SSE fixture
for both `cargo run` and its example test. These behavioral tests need no API
credentials:

```bash
cargo test --no-default-features --example frame_agent
cargo test --no-default-features --example frame_plugin
cargo test --no-default-features --example signal_reaction
cargo test --no-default-features --example debug_prompt
cargo test --no-default-features --example support_preparation
cargo test --no-default-features --example application_fork
cargo test --no-default-features --test component_runtime_visual_acceptance
```

The ordinary Chess executable uses a live provider and Stockfish. Its
deterministic tests and credential-free check/help paths are:

```bash
cargo test --no-default-features --example chess_agentview
cargo check --no-default-features --example chess_agentview
cargo run --no-default-features --example chess_agentview -- --help
```

[`chess_agentview`](docs/chess-runtime-target.md) uses one native
`Application<P>` with a Component-owned `Signal<ChessState>`. A pure reducer
owns legal moves, retries, terminal decisions, and turn policy; a retained
`use_coroutine` owns Stockfish, and `use_preparation` waits for its work before
the next model turn. One strict multi-element streaming
contract requires a nonempty `thought` before one `choose_move` or `resign`;
the top-level `play_chess` function mounts and runs the `Application`, then
waits for Stockfish cleanup before consuming it with `shutdown()`.
The Component owns preparation and requests normal exit after terminal engine
cleanup. Its test coverage uses reducer, scripted-provider, and fake-UCI
fixtures outside the runnable example.

## Live Chess Runs

The readable application example makes live model requests and starts
Stockfish. Configure `OPENAI_API_KEY`, the optional provider/model settings,
and an absolute `AGENTVIEW_STOCKFISH_BIN` when Stockfish is not installed at
`/usr/games/stockfish`:

```bash
export AGENTVIEW_STOCKFISH_BIN=/absolute/path/to/stockfish
cargo run --no-default-features --example chess_agentview
```

The separate production-evidence target contains deterministic coverage and an
ignored live game test for JSONL, usage correlation, deadlines, cleanup
arbitration, and post-terminal validation:

```bash
cargo test --no-default-features --test chess_agentview_live_acceptance
# Intentionally execute the live game after configuring credentials and Stockfish:
cargo test --no-default-features --test chess_agentview_live_acceptance -- --ignored --exact live_acceptance
```

See [`docs/chess-runtime-target.md`](docs/chess-runtime-target.md) for the exact
environment variables, ownership boundary, UCI lifecycle, and evidence
contract. Of these acceptance-test commands, only the ignored test sends live
Chess requests.

## Compatibility

The curated native surface is selected with `--no-default-features`.

For one minor release, the default-enabled `legacy-provider-port` feature
retains deprecated compatibility APIs: `ProviderPort`, `ApplicationHost`,
`ComponentReactionRuntime`, `EventInput`, `EventListener`, and the old
event-taking Host constructors. They are not the current architecture. New
code should use `Application<P>`, `ReactionPort`, ordinary Component roots, and
`use_provider_event_handler`.

`Application<P>` is an in-process owner, not a durable workflow or checkpoint.
The runtime does not impose one universal business loop: a Component may own
policy and retained state, as in Chess, while Skill or Plugin integrations may
keep invocation policy in an external adapter. `run()` is the default driver;
an external adapter controls scheduling only when it intentionally calls
`react()` itself. The runtime does not expose mutable port, session, history,
or Component props access from an Application.

The detailed runtime contract is in [`docs/engine.md`](docs/engine.md).

## Validation

Unit tests verify typed POM, projection/Frame items, state transitions, action results,
and delivery behavior. They must not verify prompt rendering through exact strings,
rendered substrings, snapshots, or golden files, or parse rendered prompts to recover
data. Review prompt presentation through examples and the model's
observe -> act -> feedback -> next action flow.

Run the documentation and feature gates serially:

```bash
cargo test --doc
cargo check --examples --all-features
cargo check --examples --no-default-features
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --all-features
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy --workspace --all-targets --no-default-features -- -D warnings
cargo fmt --all -- --check
git diff --check
```
