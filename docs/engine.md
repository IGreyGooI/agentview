# AgentView Engine 设计

本文是 AgentView Engine 的权威设计文档。它规定稳定边界、状态所有权、调度语义和必须保持的
不变量，不记录测试数量、提交版本或临时调试状态。

若其他设计说明与本文冲突，以本文为准。实施顺序和迁移锚点见
[`frame-driven-runtime-plan.md`](frame-driven-runtime-plan.md)。

## 1. Engine 的目标

AgentView 把 LLM 应用组织成 retained Component tree：

- Component 持有业务状态，并声明外部 target 当前需要看到的完整界面；
- Component Runtime reconcile 出完整 `RenderedProjection`；
- private `FrameSession` 将 canonical history、完整 projection 和 staged ToolOutput 编译为一个 target-ready
  `Frame`；
- `ReactionPort` 把 Frame handoff 给 Provider、Skill 或 Plugin，并返回有序 `ProviderFactStream`；
- Runtime 先把 fact 接纳进 canonical history，再向 Component dispatch provider-neutral Event；
- `Application::run()` 是默认 fixed driver；需要手动调度的 external owner 可以显式调用
  `Application::react()` 开始一次 reaction。

### 可交互性是核心设计目标

AgentView 为 LLM 提供用户界面。应用通过 Component 声明当前状态、可用操作与反馈，使 LLM 能够
观察、操作、看到真实结果，再根据变化后的界面继续行动。设计和评审应围绕这个连续的交互过程展开。

界面需要让模型知道当前可以做什么、操作需要什么输入和约束。执行后，应呈现该操作的实际结果、
进展或失败原因，以及更新后的状态和下一步可用操作。成功、进行中和失败都是模型做下一次选择所需的
反馈；已提交、等待完成和已经生效的操作应当区分。业务状态由应用持有，模型的文字不能代替执行结果。

例如搜索得到带可用标识的候选项，查看某个候选项后得到详情及相关操作，执行操作后看到实际结果。
每一次观察都支持后续行动。只有输入被正确解析、回调成功或最终答案正确，尚不足以证明可交互性；
验证还应覆盖模型操作得到的结果或状态变化、后续 Frame 中可见的反馈，以及基于该反馈继续操作的路径。

反馈的内容和交付时机也是界面设计的一部分。Component 声明模型下一次应看到的状态，后续提交的
Frame 才将更新交付给模型；Signal 写入或日志记录本身不产生新一轮观察。何时推进下一次 reaction
沿用应用的 driver 与 preparation 规则。具体 authoring 方式见 [HELP.md](../HELP.md#the-llm-is-the-user)。

错误反馈是可交互性的一个具体场景：普通模型输入错误被跳过并保留有用反馈，独立的合法操作继续处理。
业务准入、操作依赖、明确的事务要求以及 runtime 的失败与恢复边界仍按各自规则执行。

### Component 输出契约

Component 输出的是当前组件必须告诉 LLM 的完整状态声明：规则、环境、业务状态、记录或应用显式
提供的消息。这里“完整”只约束当前组件的交付要求；它不是 LLM 已知内容、canonical history
或最终 provider 请求上下文的全集。Component 不需要判断模型历史里已经有什么，也不需要自行输出
“本轮新增的消息”或 patch。`RenderedProjection` 中的完整 items 表达这份声明；成功提交时，Runtime
和交付层必须通过有效历史与本轮输入共同满足它，不要求每次请求都重复序列化全部内容。

有效历史可能含有旧状态、较早对话、provider assistant output 及已接纳的 ToolCall/ToolOutput
等事实。projection 中的内容消失不自动让 LLM 忘记这些历史；普通 user/developer XML 的
`<remove>` 只声明对应状态已经语义失效，不物理删除既有 history。历史保留与实际 wire context
仍由 FrameSession、port 以及既有 System snapshot、compaction 和 context reset 规则决定，
Component 不把它当作永久保留或可精确观测的集合。

从作者视角，Runtime 与 provider port 根据各自可用的有效历史 best effort 地生成 diff 或补齐缺失内容。
best effort 指尽量复用历史、减少重复的交付优化；无法可靠复用时使用完整内容或明确报告无法提交。
普通 POM 的状态变化仍只与上次成功提交的完整快照比较；更早的同值历史不能吞掉 `A -> B -> A`。

当前 Frame 架构将这项职责分成两部分：private FrameSession 编译 canonical replay、projection diff
及缺失输入；`ReactionPort` 根据自己的 wire history、continuation 和 provider 能力编码最终请求。
因此 port 不另行推断组件语义 diff，也不持有第二份组件 baseline。旧 `ProviderPort` 是兼容接口名称。

通常的 assistant output 由 provider/runtime 的历史路径保留和管理，Component 无需重新声明模型
之前说过的话。FrameSession 保留已接纳的 canonical output，port 保留 provider-specific history
和私有协议状态。若 Component 自己显式提供 assistant message，它属于组件 authored projection，
按当前完整声明处理；assistant role 本身不意味着它是 provider 产生的 output。
这类 authored assistant message 的新增和变化仍参与普通快照比较，其消失按既定规则不生成删除 patch。
组件通过 `view! { #[assistant] ... }` 声明它，沿用 `#[user]` / `#[developer]` 的角色继承和连续合并规则。
捕获结果为 `Message(Assistant, POM)`，provider 自动输出仍为独立的 `AssistantText`；即使最终文字相同，
也不把这两类 canonical 内容按文本合并。普通 authored assistant 变化时发送完整当前 POM，
显式组合 `#[diff]` 时仍使用已有字段策略。

需要每轮重发的 policy 或上下文使用 `#[developer(repeat)]` / `#[user(repeat)]`。这类声明在每次
提交的 Frame 中发送完整当前 POM，即使内容没有变化。没有 `ephemeral` 时，`repeat` 优先于
`#[diff]` 的输出选择，但 diff baseline 仍随成功 handoff 正常维护；仅 render 或 prepare 不算提交。

需要每轮可见但不留存原始 prompt 的上下文使用 `#[developer(ephemeral, repeat)]` /
`#[user(ephemeral, repeat)]`，参数顺序不限。`ephemeral` 管理历史保留，必须显式搭配 `repeat`；
单独 `ephemeral` 是编译错误，assistant 和 System placement 不支持它。每个 Full 或 Delta Frame
都携带完整当前 ephemeral POM，不做 omission 或 semantic delta。它们不进入 canonical transcript、
retained provider history、continuation baseline 或 compaction source，也不建立 semantic diff baseline；
其消失不输出 `<remove>`。private complete checkpoint 仍可保留当前声明的完整值。
模型 reply、reasoning、ToolCall 和 ToolOutput 保持既有留存规则，即使内容引用了临时上下文。

placement 作用于 `view!` 中紧接着的声明节点及其子树。标在组件调用前时，覆盖该组件及其子组件
输出的普通 POM；不影响后续兄弟声明，也不表示作用于整个 `RenderedProjectionNode` 归属分组。
外层 placement 优先于内层 placement，role、repeat 和 ephemeral 设置一起继承。捕获时只有同组件、
同 role、同 repeat 和 ephemeral 设置的连续内容才可合并；不同交付模式即使同 role 也生成不同 item。
repeat 是内部交付元数据，不渲染为 POM 标签，不要求声明 item 或 slot。没有 `ephemeral` 的 repeat
内容消失仍按普通 user/developer XML 删除规则处理；assistant 和 System placement 不支持 repeat 参数。

ephemeral 同样不添加 POM wrapper。声明可以出现在普通内容之前，跨组件也不报顺序错误。
compiler 按已有 projection node/item traversal 稳定收集 ephemeral prompts，provider 编码时统一追加在
`replay -> staged_inputs -> ordinary projection` 之后；ephemeral 之间保留 traversal 相对顺序。
工具定义和原生调用/结果记录不受 ephemeral placement 影响，仍经正常 ToolCatalog 和 canonical path。
legacy `ApplicationHost` 和直接 legacy `ProviderPort` 提交不具备该保留契约，遇到 ephemeral projection
必须在 handoff 前明确拒绝。

### 完整提示词字符串

`view!` 根级动态表达式中的 `String`、`&String`、`&str` 转成一个 `RawTextNode`，承载已有的完整
提示词。它是 POM document 内的原文 block，不是 paragraph 或 inline text。document 级渲染保留
其中的换行、缩进、Markdown 和 XML 样例，不解析内部格式、不添加 XML 包装、不做 Markdown/XML
转义。多个 block 之间仍使用既有 document 分隔符；不承诺跨 block 拼接后与字符串直接连接相同。

`#[system_once] { system }` 将这个节点放入 System snapshot；角色属性不决定文本解析方式。
普通 user/developer 原文按完整值进行相邻比较，相同省略、变化完整输出，消失不产生删除 patch。
原文中的 `<tag>` 不构成 POM XML，不能被 XML diff 或 slot 扫描解释。显式 `#[diff]` 不会将原文
拆成字符或行级 patch；`repeat` 仍完整发送当前值。System 保持独立的 replace/clear 路径。

quoted 文本模板和显式 Markdown 节点保留其 inline 上下文校验和声明的格式，正文不做 Markdown 转义。
根级字符串适配不改变 `String` 的字段编码，也不放宽 `TextNode` 的 block 转换约束。底层 API
通过 `Document::from_raw_text(...)` 构造同样的原文内容。

### POM 与提示词渲染边界

POM 不是 XML。`XmlNode` 等类型名和标签形状只表达 POM 的结构，不承诺渲染结果是合法 XML。
渲染出的 prompt 是给 LLM 阅读的界面，不是供代码消费的序列化协议。应用、runtime、provider adapter
和测试都不得反向解析 prompt；XML parser、正则、字符串切分或截取都不能用来从中恢复字段、schema、
身份或状态。需要这些信息时，直接访问 typed POM、projection、Frame 或结构化 action descriptor。
diff 和状态判断在结构化数据上完成，渲染文本不提供机器解析契约。

POM 正文、原文 block 和属性值保留原始内容，不添加 XML 实体或 Markdown 转义，也不因 XML 字符合法性拒绝正文。
显式 Markdown 节点和 quoted 文本模板也遵守同一规则；`<`、`>`、`&`、引号、反斜杠、下划线和已有实体文本均直接保留。
标签结构继续按既有规则作层级缩进，包括嵌套的多行内容；正文自身的相对缩进和 CR/LF 保留。
标签节点内显式 code span / code block 的正文同样不做实体转义。
显式 Markdown 节点只提供其声明的格式，不给正文添加反斜杠，也不将行首空格或制表符编码成实体。
JSON 数据及 Provider request 仍使用 JSON 自身必要的转义，不再叠加 XML 或 Markdown 转义。
该规则只适用于发给模型的提示词；模型输出中的 XML 动作仍按既有 parser 和校验规则处理。

Unit test 不验证 prompt 渲染，不断言最终字符串、渲染片段、排版或 prompt snapshot/golden，
也不通过解析 prompt 构造断言。测试直接验证 typed POM 的节点与值、projection/Frame 的有序 items、
状态变化、动作结果和交付行为。提示词呈现通过示例和 observe -> act -> feedback -> next action
交互评审；固定渲染文本不能证明模型获得了可继续操作的界面。

```text
application owner
      |
      | Application<P>::run() (default)
      | or one explicit react()
      v
Component Runtime -> complete RenderedProjection
      |                         |
      | private bindings        | private FrameSession
      |                         v
      |                  Full | DeltaFrom Frame
      |                         |
      |                         v
      +------------------ ReactionPort
                                |
                         ProviderFactStream
                                |
                  canonical commit -> Component dispatch
```

Engine 保证 structured handoff、因果顺序、history/diff 一致性、取消和资源回收。它不替业务决定棋步
是否合法，也不把 Provider continuation 或 Component projection 当成业务数据库。

## 2. 所有权边界

### Component Runtime

Component Runtime 是业务权威，拥有：

- mounted Component identity 和 mount generation；
- `use_signal` state；
- 每个lexical `use_preparation` hook的identity与本次render的声明；
- Component tree 表达的完整业务 POM；
- latest committed complete `RenderedProjection`；
- retained provider-event handler slots；
- 每次 render/reaction generation 的 private dispatch bindings。

Signal 写入立即成为业务事实。Engine 不自动复制或回滚 Component state。业务需要事务性时，应在业务
Component 内先校验，再一次性写入自洽的新状态。

`RenderedProjection` 始终是完整值，不是 patch。Runtime 可以跳过 clean subtree 的重复执行并复用
retained fragment，但这只能是内部优化，不能让 projection 变成 partial。
preparation completion仅属于当前显式operation；Runtime不保留key、readiness或其他跨operation cache。

### 可替换定义与持续实例

公开的 `ComponentDefinition` 拥有 logical type ID、compatibility key 和
`Fn(&mut ComponentHooks) -> Result<Component, ComponentDefinitionError>` renderer。
外部实现通过 `instantiate(instance_key)` 声明实例，通过公开 Component 构造方法和既有
tool / Decision / action builder 生成同一套 typed POM 与 Frame 输入，不依赖 Rust authoring 宏。
`ComponentHooks` 的显式 `u32` site 直接使用原生 Signal、preparation、task、handler、exit 和
reaction-request lifecycle；AgentView 持有全部 retained slots 和 mount generation。

实例身份由 parent、ordinary/System scope、instance key、logical type 和 compatibility key
决定，使用 owned、length-prefixed segments，不能因分隔符而别名。相同 parent/scope 下重复 key
拒绝。keyed sibling reorder 保留实例；definition version 不属于实例身份。一个 definition
可在不同 key 下重复实例化，各自拥有独立状态。兼容 key 保留 hook order/site/kind/count/type；
违反时以 fallible definition error 拒绝候选。更改 type 或 compatibility key 挂载整个新 subtree。

`Application::mount_definition` 与 `update_definition` 是正式入口。update 提供包含 children
的完整 root snapshot，在没有 active Main / Temporary 和其他 maintenance 的边界接纳；否则
返回 typed `Busy`，由调用方在旧 operation 结算后显式重试。已提交 Frame 的 private bindings
保留原实现、schema 和原 `EventContext`，全部结算之前不替换定义，不将旧事件重新路由到新实现。

Runtime 在 retirement 之前完整 staging 并验证 renderer、key、hook shape 和当前 session/target
的 Frame preparation；`Rejected` 不改变原定义、mounts、state、tasks、projection 或 version。
验证不 handoff、不推进 canonical history、receipt 或 diff baseline。render 中 Signal write
被拒绝；user renderer/initializer 的任意外部副作用不具有回滚保证。hook error 即使被 renderer
忽略仍拒绝候选；user panic 沿用原有原 payload unwind 与 terminal 规则。

验证通过后提交 topology 并 fence removed/incompatible mounts，安装新 root、推进
application-local `DefinitionVersion`，abort 并 await 全部旧 mount tasks，然后发布 replacement
projection 和启动新 mounts。
兼容实例保留原 task/service/inbox；新 renderer 传入但未使用的 factory 被丢弃，不隐式交接 future。
旧 capture 在其 callback / task 完成或 retirement 后按所有权释放。提交此 lifecycle transition
之后的 infrastructure fault 是 terminal `Runtime`，不宣称恢复已经 fenced 或 abort 的旧实例。
成功和错误都返回实际 `effective_version()`；version 从一开始，只在接受新定义时推进，独立于
FrameRevision 和 projection revision。retirement 期间 accepted definition version 可以先于
published projection；projection revision 仅在发布时推进。已接纳 update 的 waiter 被取消不取消
独立 owner 的清理和发布。

update 不执行 preparation、不 submit，也不建立 readiness cache；含 preparation 的新 projection
按既有规则 provisional，下一次显式 prepare/reaction 执行 barrier。显式唤醒保持原生 sticky、
coalesced、mount-fenced `ReactionRequest` 语义；更新或 task completion 不隐式启动 reaction。
详见 [dynamic Component API](dynamic-components.md)。

### Application<P>

`Application<P>` 是同一棵 mounted Component tree 的编排 owner，长期持有：

- 一个 Component Runtime 与共享业务 Signals；
- 主线 `P: ReactionPort`、private FrameSession 和 history/diff/receipt 状态；
- 至多一个活跃 Main，以及独立的 Temporary port/session/admission/streaming 状态；
- 已接纳 reaction 的任务、中断、结算和恢复所有权；
- 成对保存的稳定 canonical/provider checkpoint template。

Application 不公开 mutable port、FrameSession、history commit 或替换主 port 的 API。
`react()` 的 `&mut Application` 借用只覆盖同步准入，不随 operation 存活；后续事件可以再次发起
reaction，与先前 stream 重叠。每次 preparation 仍有自己的 hook 完成记录，没有跨 operation
readiness cache。

```rust
impl<P: ReactionPort + 'static> Application<P> {
    pub fn mount(
        root: impl Fn() -> Component + Send + Sync + 'static,
        port: P,
    ) -> Result<Self, ApplicationFault>;

    pub fn current_projection(&self) -> ProjectionSnapshot<'_>;
    pub fn exit_handle(&self) -> ApplicationExitHandle;
    pub async fn prepare(&mut self) -> Result<ControlFlow<ExitReason>, ApplicationFault>;
    pub async fn wait_for_reaction_request(&mut self) -> Result<(), ApplicationFault>;
    pub fn take_reaction_request(&self) -> Result<bool, ApplicationFault>;
    pub async fn run(&mut self) -> Result<ExitReason, ApplicationFault>;
    pub fn react(&mut self, ephemeral: bool) -> Result<Reaction, ApplicationFault>;
    pub fn shutdown(self) -> impl Future<Output = Result<(), ApplicationFault>> + Send;
}
```

`mount()` 同步发布完整 bootstrap projection，不提交请求。含 preparation declaration 时，初始 projection
可以是 provisional；`ProjectionSnapshot::is_prepared()` 明确区分。`prepare()` 仲裁共享 tree 的
preparation/reconcile，不 declare、构造 Frame candidate 或 submit；运行中的网络流可以继续。
每个新 `prepare()` 和 reaction 都重新运行全部 active preparation；普通准备失败可由下一次显式
operation 重试。丢弃 preparation future 会取消该 preparation；丢弃 Reaction waiter 不取消 operation。

### 异步 Reaction handle

```rust,ignore
app.react(false)?.await?; // 建立已完成、工具协议闭合的 checkpoint。
let main = app.react(false)?;
// 后续业务事件发生时，main 仍可能在 streaming。
let branch = app.react(true)?;
let id = branch.id();
let kind = branch.kind(); // ReactionKind::Temporary
branch.interrupt()?;
let outcome = branch.await?;
main.await?;
```

`Reaction` 是可 Clone 的控制与等待 handle，复用 ReactionId，在准入时分配身份，早于 preparation。
同步准入后 Application-owned Tokio task 即推进操作；不依赖首次 await。
`IntoFuture` 为每个副本创建独立 waiter；丢弃 handle 或 waiter 不取消请求。
同步错误表示准入失败，异步准备、提交和执行 fault 由 waiter 报告。
`ReactionOutcome::{Completed, Interrupted, Exited(ExitReason)}` 表达 runtime 结算，不替代业务结果。

port 可通过 `next_session_frame()` 延长当前 handle。每个有限 fact stream 正常闭合、工具与回调
结算、Component post-reconcile 完成后，Application 调用该 hook。`true` 在同一 port、
FrameSession 和 ReactionId 上执行新的 preparation 与 Frame 提交；每个提交保留独立的
FrameRevision、generation-exact bindings 和 streaming contract attempts。`false` 完成 handle。
hook 等待期间继续仲裁定向中断、Component exit 和 task panic；丢弃 waiter 仍不取消 operation。
`use_reaction_completion` 在每个有限 Frame exchange 正常结算时运行，事件来源携带该 Frame 的
revision。其状态更新先完成 post-reconcile，再进入会话 hook。

`use_frame_refresh()` 为 Component 提供绑定挂载的显式交付句柄。异步业务事件先写 Signal，再按事件意图调用：
- `request()`：静默交付更新后的上下文（不触发新回复）；
- `request_and_respond(correlation, instruction)`：保留当前回答并在其终态后交付更新后的上下文再发起接续回复（steer）；
- `interrupt_and_respond(response_id, instruction)`：针对指定活跃回复先尝试取消或直接抢占，再交付更新后的上下文并发起替换回复（interrupt）。
当前 Qwen Smart Turn v2 提供此能力。调用成功表示请求已入本地队列，实际交付由 provider 事件报告。旧挂载的句柄在请求入口失效。

Qwen Smart Turn v2 的 `QwenRealtimeVoiceInput::refresh_context()` 是显式的上下文交付控制。
应用先更新 Component Signal，再调用它；普通 Signal 写入仍只触发本地投影刷新。
等待输入时，port 以 `ContextRefreshRequested` 结束一个尚无模型输出的 exchange，runtime 在同一
ReactionId、FrameSession 和 port 上重新 preparation、handoff 当前 Frame。该控制不进入 canonical
模型输出，不调用 completion hooks，也不发送 `response.create`。已开始的语音或回答保留其正常边界。
port 在可选上下文设置期间缓存抢先到达的响应事件，`ResponseFrame` 将其回调绑定到此前已交付的
Frame；整份上下文的 items 确认之前不发布新 Frame 的输出归属。缺失旧回调时只返回该工具不可用，
不执行新 Frame 的副作用。可选 update 的客户端拒绝恢复此前的交付快照；可选 context item 的拒绝
记录观测并丢弃该项，语音继续。调用成功只表示已排队，不保证远端已接纳；完整 task snapshot 宜用
ephemeral developer projection，在后续授权的 Frame 中重新声明当前状态。其他 voice provider
对该可选控制返回本地不支持错误，不生成语音。

需要主动回复时显式调用 `refresh_context_and_respond()`，或用
`refresh_context_and_respond_with_instruction(trusted_text)` 提供本次回复的可信简短指令。
全部上下文 ACK 后，以服务端生成的 user/input_text 写入一次临时控制指令，等待其
自身 ACK 后发送一次 `response.create`；与已需执行的 native tool 续轮合并，不额外重复生成。
临时指令在该回复结束后删除；用户在插入阶段抢先开始一轮时，删除本次指令并跳过可选生成。
相关客户端拒绝只丢弃这次可选控制，不关闭既有语音。后续普通 Frame 不携带该一次性指令。
`interrupt_and_respond`（底层对应 `QwenRealtimeVoiceInput::replace_context_response`）由 socket reader 确认目标回复仍在生成，先发送 `response.cancel`：
- 若当前回复为手动/主动回复且取消成功，待 `response.done(cancelled)` 后将新上下文交给正常 Frame 流程并起答；
- 若当前回复为 Qwen Smart Turn v2 语音自动回复，服务端会拒绝 `response.cancel`（`param == "response.cancel"`）并继续播报原回复；此时只要目标回复仍活跃且期间无新的用户语音或正式文字介入，SDK 不再丢弃替换，而是记录 `agentview.context_replacement_preempting` 并立即推进下一 Frame（`session.update` + 上下文 item + 一次性 `role=user` 指令 + `response.create`）直接抢占旧回复。
- 旧回复已结束、已被后续回复取代或用户输入取得会话时，仍丢弃本次替换。Qwen 的 `response.cancel` 无 response ID 参数，SDK 先处理已到达的服务端事件，并以当前可见的回复 ID 校验目标；服务端仍可能在校验和处理取消之间推进。

raw media 订阅中的 `agentview.context_refresh_applied/incomplete/rejected`、
`agentview.context_response_requested/skipped`、`agentview.context_replacement_preempting`、
`agentview.text_response_preempting`、`agentview.response_preempted` 与
`agentview.stale_response_event_ignored` 是本地交付与协议观测，独立于 tracing filter，
只含 provider session、opaque Frame revision、response ID、固定原因和计数，不携带上下文、任务结果或指令正文。

同一 Qwen 语音 Application 通过 `submit_text(text)` 或
`submit_text_with_correlation(correlation, text)` 接纳正式文字。它经既有 Component 的有界入口，
在同一 Reaction、WebSocket 和正常 Frame 边界发送 `role=user`、原样 `input_text`；相同文字的
两次提交仍是两个独立输入。正式文字优先于尚未开始的完成通知；已有回答先收到 `response.cancel`，
若取消成功则待该回答的终态后再交付新文字；若 Smart Turn v2 语音自动回复拒绝 `response.cancel` 且当前
无正在进行的麦克风语音，则发布 `agentview.text_response_preempting` 并立即以用户文字
`conversation.item.create` + `response.create` 抢占旧回复（若此时麦克风正在说话，则待 `turn_invalid`
或该轮语音结束后再进入抢占）。若用户语音抢先，已确认的文字项继续保留，等待语音终态后起答，
不重复插入 user item；没有可确证归属的自动语音回答不会绑定到文字回执。
Component 的 `use_future` 分别推进有界麦克风入口与有界文字控制入口；暂停麦克风交付或连续
收到 provider 音频不能挡住文字取消控制。两条入口仍由同一 socket owner 串行交付，麦克风
原有的响应终态边界保持不变。Finish 先等待文字控制转交，再沿麦克风队列正常结束输入。
只有 socket 的 `response.cancel` 写入成功后，raw 订阅才发布
`agentview.text_response_cancel_sent` 并携带被取消的旧 `response_id`；这证明命令已发送，
最终是否取消仍取同一 response 的真实终态（或隐式抢占结算），不以本地停止播放代替 provider 取消。

Qwen Smart Turn v2 在被新 `response.create` 抢占时，通常不会补发旧回复的 `response.done`，而是直接下发
新回复的 `response.created`（随后可能仍有少量旧回复残余 delta 或迟到的 `response.done`）。SDK 对此采取
非破坏性观测处理而非协议断连：当活跃回复未结束即收到新回复的 `response.created` 时，先以
`QwenRealtimeResponseStatus::Cancelled` 收口旧回复（依次发布旧回复的 `ResponseEnded(..., Cancelled)`、
观测事件 `agentview.response_preempted` 与新回复的 `ResponseStarted`），并将旧 `response_id` 记入有界
`retired_responses`（容量 32）；后续迟到的已退役回复音频、转写、output item 或 `response.done` 仅记录
`agentview.stale_response_event_ignored` 并安全丢弃，不污染新回复也不断开 WebSocket。真正畸形载荷或从未
启动过的未知 `response_id` 仍保持协议错误处理。

`submit_text*` 与 `respond_with_correlation(correlation, trusted_instruction)` 等待实际 item ACK
和首个 `response.created`，返回带真实 `item_id`、`response_id` 的 `QwenRealtimeTextTurn`。
其 `completed().await` 等待 native tool 续轮以及 Frame 回调结算，再返回最终 response ID、
原始回答文字、completed/cancelled/failed/incomplete 状态与 provider fault。丢弃 waiter 不撤回
已排队输入。`queue_context_response(correlation, trusted_instruction)` 仅等待排队；可信完成通知
逐条 FIFO 保留，语音竞争只推迟未开始的通知。单条客户端拒绝或失败终态只结算该条，语音继续。
文字与完成通知共用最多32条待结算请求，每条最多64 KiB；超过限额只拒绝新请求。

correlation 只存于 SDK 本地。raw 订阅中的 `agentview.text_response_started/completed`、
`agentview.context_response_started/completed/failed` 携带该值和真实 response ID；未起答失败可能
没有 response ID。`text_correlation_for_call(call_id)` 在 native tool dispatch 前冻结归属，
`text_correlation_for_response(response_id)` 在响应开始时冻结归属，两类查询各保留最近128项。
`current_text_correlation()` 仅供下一 Frame preparation 选择文字上下文，不代替具体 tool call
归属。普通 Signal 写入依然只刷新本地投影，不新增生成请求。

`app.react(ephemeral: bool)` 在准入时选择历史分支。`ephemeral=true` 始终创建 Temporary，
即使没有活动 Main，也不领取或推进主 port/session；每次都从最近的合法主 checkpoint 创建新 sibling。
`ephemeral=false` 保留自动分类：没有占用主线执行位时为 Main，否则为 Temporary。
这里的参数控制整次 reaction 的历史与 provider 状态隔离，与 POM 的 ephemeral 输入留存属性独立；
分支中的业务 Signal 和动作效果仍按下文共享规则执行。
Main 正常完成且工具协议闭合、
staging 为空后，成对保留 canonical history 和 provider 私有上下文作为新 checkpoint；没有新合法
checkpoint 时保留旧版本。首次 Main 可以从空历史启动；尚无 checkpoint 或 port 不支持独立临时
请求时，Temporary 明确拒绝，包括显式 `ephemeral=true`，不得回退为 Main。
父缓存过期或不兼容时同样保持此拒绝规则。kind 一经返回固定，中断 Main 不提升其他 Temporary。

Main 按 handoff/admission 规则推进主 canonical history、continuation、staging、receipt 和 baseline。
Temporary 使用固定 checkpoint 和独立协议状态，不消费、更新或重置主线状态。共享 tree 和 Signal
写入仍是真实业务效果，不提供事务隔离或回滚。保留的 native tool history 和 XML feedback 按 lineage
选择，Temporary 的模型记录不会自动进入 Main。历史独立的并发 sibling 可使用相同局部 call_id；
同一 retained 协议 lineage（包括继承的 checkpoint prefix）中的 canonical call_id 仍须唯一，
不会覆盖旧历史或自动重映射 wire 身份。

一个已结算 Temporary 用 `branch.react()?` 继续自己的 scratch，返回新的 ReactionId；同一 lineage
至多有一轮活跃，后续需使用最新返回的 handle。可继续的 handle 存活时保留临时上下文，丢弃全部
相关 handle 后可回收。Main 后续轮次仍通过 `app.react(false)?` 发起。

`interrupt()` 只请求中断指定 reaction，终态后幂等；不会中断其他 reaction、伪造 completion 或请求
Application exit。等待在必要结算和清理完成后返回。managed recovery 未解决时，worker、执行位和
恢复 fence 仍归 Application，waiter Pending；`recover_streaming_attempt()` 或 shutdown 继续恢复。
恢复完成不把本轮原始 fault 改写为成功。普通终态结果支持多 waiter；user panic 保留唯一原 payload，
在第一个观察边界传播，Application fail closed，其他 waiter 不复制 payload。

`ReactionPort::fork_temporary()` 是可选、object-safe 的同步能力，默认拒绝。支持者返回 fresh identity、
相同 profile、FullRequired 的独立 port，保留精确 canonical prefix 和必要私有 artifacts；不提交、观察
或启动后台工作。Application 保留独立 template，Main streaming 借用主 port 时从 template 创建 sibling，
不会用一把覆盖整个 stream 生命周期的锁串行化网络。native Responses 和 Debug 支持该能力。

Ark caching 打开且有合法远端父节点时，Temporary 继续固定已保存、未过期的父 `previous_response_id`，发送 `store:false`，
每次补发该远端父 prefix 之后的完整 retained suffix，包括 checkpoint 中尚未存储的 Main 内容和
分支新增协议项；子响应 ID 不成为新父 checkpoint。普通非缓存 Responses 在独立分支重放其 wire
history，仍 `store:false`。详细来源、资源生命周期与交互契约见
[parallel-reactions-design.md](parallel-reactions-design.md)。

首次 Main 含 ephemeral 输入而明确未存储、没有远端父节点时，只有完整 terminal envelope、output
ledger 和 usage 验证通过，才封存完整 retained wire 的本地 proof，允许创建 Local Temporary。
Local 固定完整 wire prefix、System、工具定义及 parallel-tool 设置，每次上传完整 retained context；
即使子轮没有 ephemeral，也保持 `store:false`，不发送 caching 或 `previous_response_id`。
原始 ephemeral 输入不进入该 prefix。未完成、协议未闭合、proof 不匹配的窗口不可分叉；已有远端
父节点过期或损坏也不可直接降级为 Local。Local 与 Remote 均不得推进 Main 或兄弟分支的 cursor。

普通 Main 中的 POM ephemeral 输入不改变 reaction kind。Ark 请求发送 `store:false`，同时尽量保留
最近一次已完成、已存储且兼容的父 `previous_response_id`；本轮未存储的响应 ID 不替换该父节点。
父节点覆盖 retained wire 的精确前缀，以 item count 和 JCS SHA-256 proof 验证，包含 private artifacts；
不能把当前全部本地 wire history 视为远端已覆盖。其后的普通输入、assistant output、reasoning、
ToolCall 和 ToolOutput 按既有规则保留，每轮按原协议顺序补发该 suffix，最后追加完整当前 ephemeral
prompts。旧 ephemeral 原始输入不在下一轮 suffix 中。下一轮不含 ephemeral 的 Main 可以发送
`store:true`，继续同一父节点并补齐该 durable suffix；只有完整 terminal envelope、output ledger 和
usage 都验证通过后才安装新父响应及覆盖 proof。

Main 复用父节点仍要求 Delta、相同 System、完整工具定义及 parallel-tool 设置、未过期的已完成响应和
匹配的 wire prefix proof。Full、不兼容配置、失效 prefix 或已安装 compaction 不复用旧节点；无可用父
节点时发送完整 retained context，含 ephemeral 时仍 `store:false`。失败、取消和未完成响应不安装新
cursor，保留既有 continuity loss、恢复和结算规则。可用父节点之后的完整 durable suffix 同样进入
Temporary checkpoint，但不会被错误标为已远端存储，也不会改变 Temporary 的固定父节点规则。

`run()` 是默认顺序 Main driver；若已有 Main，先等待它结算，再发起下一 Main，直到正常 exit 或首个
fault。run waiter 被丢弃不取消已接纳的 reaction。owner 仍需停止业务资源并 consuming shutdown。
shutdown 调用立即关闭准入、中断全部 reaction 并开始独立清理；取消其 waiter 不取消清理。
`fork`、`fork_to` 和 `reset_model_context` 要求所有 reaction 空闲，不越过 recovery fence。

`use_application_exit()` 和 `exit_handle()` 提供 mount-fenced 正常退出句柄。
退出与每次提交许可同步仲裁：退出先记录则不 submit；提交先取得许可时允许当前 reaction 结算，
再报告 Exited。continuity retry 重新检查许可；exit 不吞掉 fault/panic，也不代表业务资源已清理。

`ReactionRequest::request()` 只记录 sticky demand，重复请求在 driver 消费前合并。
`wait_for_reaction_request()` 等待并消费，`take_reaction_request()` 非阻塞消费，没有请求时 `Ok(false)`。
它们不 render、declare 或 submit；入口保留 mount fence、supervisor 关闭和原 task panic 仲裁。

### 新 port 上的独立 Application 分支

任意源 `P: ReactionPort` 均可从显式业务 snapshot 创建新的 `Application<Q>`：

```rust
impl<P: ReactionPort + 'static> Application<P> {
    pub async fn fork_to<Q: ReactionPort + 'static>(
        &mut self,
        root: impl Fn() -> Component + Send + Sync + 'static,
        target: Q,
    ) -> Result<Application<Q>, ApplicationFault>;

    pub async fn fork_to_with_commands<Q: ReactionPort + 'static>(
        &mut self,
        root: impl Fn() -> Component + Send + Sync + 'static,
        target: Q,
        input: CommandInput,
    ) -> Result<Application<Q>, ApplicationFault>;
}
```

`fork_to` 消费调用方提供的 fresh target，要求其 identity 与源 target 不同，且声明
`FullRequired`。Q 的类型、模型配置和 FrameProfile 可以与 P 不同；各自始终固定自己的 logical
target/profile。源 port 无需 `ForkableReactionPort` 或 `Clone`，该操作不调用它的 `declare`、
`fork`、reset 或 `submit`。

子应用使用全新的 FrameSession、namespace、revision 序列、Component mount、hook state、Signals、
handlers、preparation、tasks、exit、driver demand 和可选 command inbox。canonical history、
ToolOutput staging、delivery baseline 及 provider-private context 均不从源导入。首次 handoff 必须
为 Full，输入来自 child root 当前声明的 System、业务 POM、工具及 ephemeral context；若 root
显式声明业务记录，它们是子应用当前输入。业务 snapshot 的一致性由 owner 保证。

源 Application 需通过 runtime 健康与未退出检查；其未交付工具结果、正在处理的 command、mount
retirement 或 streaming recovery 不阻止这个独立 mount。源的 session、staged results/receipts 和
demand 不被消费或提交。源模型或 port 不可用本身不阻止使用新 target；已终结或 panic 的源 runtime
仍遵守既有 fail-closed 契约。

bootstrap 在启动子 Component tasks 前按目标自己的 profile 预检初始 Full 预算，不 commit 或提交
Frame，也不运行 Component preparation。成功 mount 按正常规则启动子 Component tasks。调用需
当前 Tokio runtime，owner 后续显式推进两个 driver 并分别完成 consuming shutdown。
target 和部分构造的子应用在失败或取消时由 cleanup owner 收尾；取消 waiter 不丢弃清理，源
Application 持有其完成句柄。初始化失败不推进源 session/port；业务代码的状态写入和外部副作用不回滚。
结果与进度通过显式业务消息交换，并在接收方后续 Frame 中交付。

### 保留历史的 Application fork

`ForkableReactionPort: ReactionPort + Sized + 'static` 是可选能力：

```rust
#[async_trait]
pub trait ForkableReactionPort: ReactionPort + Sized + 'static {
    async fn fork(&mut self) -> Result<Self, ReactionPortFault>;
    fn validate_fork_frame(&self, frame: &Frame) -> Result<(), ReactionPortFault>;
}

impl<P: ForkableReactionPort> Application<P> {
    pub async fn fork(
        &mut self,
        root: impl Fn() -> Component + Send + Sync + 'static,
    ) -> Result<Self, ApplicationFault>;

    pub async fn fork_with_commands(
        &mut self,
        root: impl Fn() -> Component + Send + Sync + 'static,
        input: CommandInput,
    ) -> Result<Self, ApplicationFault>;
}
```

fork 将 private FrameSession 与 port 的同一历史分支点成对复制，返回独立 Application；
每个实例拥有独立主 logical target 和 reaction 调度；fork 要求源实例所有 reaction 空闲。业务 owner 导出 owned typed snapshot，
由新的 root 初始化自己的 Signals；框架不复制任意 hook value、handler、正在运行的 future 或
外部副作用。`&mut Application` 不冻结 Component tasks 或外部业务状态，snapshot 一致性由业务保证。

子应用继承已接纳 canonical history、对应的 provider wire history、required private reasoning
与已安装 compaction artifact。它获得新的 target identity、FrameSession namespace 和 revision
sequence，port 首次声明 FullRequired。继承 checkpoint 只提供历史归属证明，不能授权新 mount 的
Delta；第一次 successful Full handoff 才建立子 delivery baseline。现有 scope transition、
AmbiguousProjectionProvenance、exact canonical prefix 与 System/compaction binding 校验均保留。
子 root 显式声明 System；省略仍表示 clear。历史 ephemeral 原始 prompt 不进入继承的 canonical/wire history，当前 ephemeral
内容由子 root 声明；已保留的模型输出与工具事实继续继承。

fork 只允许源应用无退出请求、无未完成 mount retirement/正在处理的 command、无 streaming
recovery，canonical 工具调用已闭合且 ToolOutput staging 为空。reaction 返回不保证这个条件：
已完成工具结果和取消 fallback 仍可能等待下一次 handoff。拒绝 fork 不提交 Frame、不消费 receipt
或 reaction demand、不运行 preparation。源任务 panic 保留原 payload 并优先传播；fork await
期间新增的退出请求在子任务启动前重新检查。

port 的 fork 不改变源 cursor、continuation 或后台工作；子 port 不共享可变 delivery/failure 状态、
worker、候选安装状态或 monitor。HTTP client、显式 observer sinks 与线程安全 compaction policy
可以共享；policy 对象的内部状态因此也可共享，但每个 port 的 policy 替换、worker 和安装独立。
普通构造失败和取消不损坏源应用。不可分支的 port 无需实现该能力。

`validate_fork_frame()` 在子 Component tasks 启动前，对初始 Full 检查 target/profile、canonical
prefix、私有 artifact、System 和 wire budget；它不 submit、commit 或启动 compaction。当前初始
projection 可以含 preparation；这次检查不运行 hooks，也不能替代实际 reaction 的重新校验。
调用需要当前 Tokio runtime。成功 fork 按 mount 规则启动新的 Component tasks，driver 仍由宿主显式推进。

部分创建的子资源由独立 cleanup task 持有，取消 fork waiter 不取消清理。父应用持有 cleanup
完成句柄；后续 fork 与 consuming shutdown 等待它们完成，后者即使遇到 panic 也先 drain 其拥有的
fork cleanup，再传播原始 shutdown panic。未发布子应用的 cleanup 先 fence mounts、
join tasks、shutdown port，再传播未消费的子任务 panic；普通 failed-child cleanup 不阻塞父应用
正常 reaction。直接或 supervised panic 后沿用 Application 不可复用契约。

分支后的输出、动作和退出请求不自动合并。业务通过显式消息或共享服务交换结果，再在接收方后续
submitted Frame 中交付结果、失败、进度和可继续操作的状态。每个 owner 独立完成 shutdown。
接口背景与验证场景见 [application-fork-design.md](application-fork-design.md)。

### private FrameSession

FrameSession 原子持有两类不同状态：

```text
CanonicalHistoryState
  handed-off canonical input
  admitted public output partial / seal / interruption
  ToolCall and ToolOutput causal facts

TargetDeliveryState
  FrameSession namespace and current FrameRevision
  retained complete projection checkpoint
  selected replay-view identity
  #[diff] complete baseline
  staged ToolOutput receipt
  disposable PreparedFrame candidate
```

Canonical history 是 shared causal truth；target delivery state 是同一 history 对一个 fixed target 的
delivery cursor。第一版二者由一个 FrameSession 持有，但不能把 revision、projection baseline 或 staged
receipt误称为 canonical history。未来多 target 可以拆开这两类 owner，不改变 Component API。

FrameSession 负责 `HistoryPolicy`、canonical replay、`#[diff]` lowering、Full/Delta 选择、hard budget、
prepare/commit transaction 和 ToolOutput staging。它不编码 Provider HTTP body，不持有 response id，
也不解析 SSE。

### ReactionPort

`ReactionPort` 是 Agent、Skill 和 Plugin 共用的 integration boundary：

```rust
#[async_trait]
pub trait ReactionPort: Send {
    fn declare(&mut self) -> Result<TargetDeclaration, ReactionPortFault>;

    async fn submit<'a>(
        &'a mut self,
        frame: Frame,
    ) -> Result<ProviderFactStream<'a>, SubmitFault>;

    async fn next_session_frame(&mut self, feedback_pending: bool) -> Result<bool, ReactionPortFault> {
        Ok(false)
    }

    async fn finish_session(&mut self) {}

    async fn shutdown(&mut self) {}
}

#[non_exhaustive]
pub enum ReactionPortFaultKind { Retryable, Terminal }

#[non_exhaustive]
pub enum ReactionPortFaultCode { Unavailable, Rejected, Protocol, Limit, Internal }

#[non_exhaustive]
pub enum ReactionPortFaultReason {
    Declaration,
    RequestPreparation,
    Transport,
    Authentication,
    Authorization,
    RateLimited,
    UpstreamRejected,
    ResponseProtocol,
    StreamTransport,
    StreamTimeout,
    OutputLimit,
    Other,
    ForkNotReady,
    ForkSnapshotUnavailable,
    ForkSnapshotIncompatible,
}

pub struct ReactionPortFault {
    kind: ReactionPortFaultKind,
    code: ReactionPortFaultCode,
    reason: ReactionPortFaultReason,
}

#[non_exhaustive]
pub enum ApplicationFaultKind { Retryable, RecoveryRequired, Terminal }

#[non_exhaustive]
pub enum ApplicationFaultCode {
    Unavailable,
    Rejected,
    Protocol,
    InvalidConfiguration,
    Limit,
    Exhausted,
    Component,
    Internal,
}

#[non_exhaustive]
pub enum ApplicationFaultStage {
    Reaction,
    Declaration,
    Bootstrap,
    Reconcile,
    Preparation,
    FramePrepare,
    Submit,
    FactStream,
    Admission,
    Binding,
    ToolOutput,
    PostReconcile,
    Fork,
}

#[non_exhaustive]
pub enum ApplicationFaultReason {
    Port(ReactionPortFaultReason),
    InvalidDeclaration,
    InvalidFrameProfile,
    NamespaceExhausted,
    TargetIdentityChanged,
    FrameProfileChanged,
    EpochRegressed,
    AcceptedRevisionInNewEpoch,
    ContinuityResetWithoutEpochAdvance,
    ReplayReplacementUnsupported,
    ForkNotReady,
    ForkSnapshotIncompatible,
    ForkCleanup,
    AmbiguousProjectionProvenance,
    RevisionExhausted,
    PendingToolCall,
    CanonicalInvariant,
    FrameBudget,
    FrameInvariant,
    UnstableContinuity,
    ProfileChangedBeforeHandoff,
    Preparation,
    PreparationGraphUnstable,
    ComponentRuntime,
    ComponentContract,
    ComponentInvariant,
    BindingLifecycle,
    EventHandler,
    ToolBinding,
    ToolLane,
    Admission(ReactionAdmissionReason),
    ToolOutput(ToolOutputStagingReason),
    FactProjectionInvariant,
}

pub struct ApplicationFault {
    stage: ApplicationFaultStage,
    kind: ApplicationFaultKind,
    code: ApplicationFaultCode,
    reason: ApplicationFaultReason,
}

pub enum SubmitFault {
    ContinuityChanged,
    ProfileChanged,
    Rejected(ReactionPortFault),
}
```

`ReactionPortFault`只保留closed、payload-free classification，不持有provider text、wire body、credential、
arbitrary source或自由字符串。`ApplicationFault`在编排边界同样只暴露payload-free
`stage/kind/code/reason`；tool/call identity和authored/model text必须在分类后丢弃。Component、handler、tool、
parser或observer panic不进入`ApplicationFault`，而是保留原payload在调用栈或 owned task 的观察边界 unwind。
`ReactionAdmissionReason`和`ToolOutputStagingReason`同样是closed、payload-free的子分类；其具体variant在
Phase 9 curated public export前保持crate-private，不允许携带任意字符串或底层source。
详细诊断属于integration-private observability。`ContinuityChanged`与`ProfileChanged`都保证pre-handoff；
前者允许Application重新declare/reprepare一次，后者在当前mount内terminal fail closed。
post-handoff `Retryable` fault或未完成stream的Drop可按port策略丢失continuity并推进epoch；后续
`declare()`只能如实给出仍可使用exact continuation的兼容`Accepted`、更高epoch的`FullRequired`或terminal
declaration fault，不能在required private state已经丢失后继续声明stale `Accepted`。post-handoff
`Terminal` fault必须成为logical target的sticky terminal state，不能降级成新epoch `FullRequired`。

port 只拥有 integration-specific protocol state：

- canonical item 到 wire item 的 deterministic lowering；
- request body、headers、transport 和 wire/token limit；
- Provider output ledger、SSE framing和remote acceptance state；
- response id、remote cursor和prompt-cache hint；
- encrypted reasoning、remote compaction和其他 protocol-required private causal artifact。

port 不拥有 shared canonical history、Component checkpoint、semantic `#[diff]` baseline或 ToolOutput
staging。它也不能在 `declare()` 中读取这些 private FrameSession 内容。

`next_session_frame(feedback_pending)` 默认返回 `false`。会话 port 可根据 XML 工具反馈或等待输入
就绪后返回 `true`，由 Application
重新准备完整当前 Component 视图并提交下一 Frame。hook 本身不得开始模型生成、提交 Frame 或
发布 ProviderFact；生成仍绑定实际成功 handoff 的 Frame。工具结果仍在下一 Frame 的 staged
inputs 中结算交付。对于要求在同一响应中收到工具结果的协议，port 可以通过
`ProviderToolCall::with_output_sender` 接收已通过 admission 和预算校验的实际结果。通知不提交
Frame。port 在原 exchange 内回传结果，并在下一 Frame 消费对应 staged input 时避免重复发送。
hook 被取消时，port 必须保留真实的输入交付状态与 continuity declaration。
`finish_session()` 在 Reaction 收束后调用一次，会话 port 可用它释放该次 Reaction 持有的连接。

port 可以拥有只计算 provider-private 候选的后台任务。正常 `Application::shutdown()` 在
Component tasks 清理后调用 `ReactionPort::shutdown()`，port 必须取消并 join 自己的后台任务后返回；
没有后台工作的 port 使用默认空实现。转发型 port 应转发此方法。普通 Drop 只保证 best-effort abort。

`declare()` 中的 `FullRequired` 只证明 port 具有不依赖具体 canonical payload 的 recovery strategy，且
当前仍保留该 strategy 所需的 required private causal state。它不声称已经验证某个 exact Full request；
因为 declaration 看不到 canonical history，这个证明只能在 `submit(frame)` 拿到 exact Frame 后完成。
port 必须在 crossing poll 前把 Full、required private artifacts、真实 wire bytes和token limit一起验证；
失败返回 structured、确定 pre-handoff 的 `SubmitFault::Rejected`。若 required state 已丢失且没有
provider-defined stateless rebuild，port 必须在 declaration 阶段 fail closed，不能声明 `FullRequired`。

旧`ProviderPort::execute(RenderedProjection)`不是这个contract的specialization；它只在新API发布后通过
default-enabled、deprecated `legacy-provider-port` feature保留一个minor release，随后删除。built-in
ports和新correctness tests不能通过legacy adapter实现。
同一个built-in provider实例不能交替驱动legacy与Frame-native state；mode只能在各自真实handoff crossing
poll claim，确定的pre-handoff local failure不claim，claim后另一入口typed fail closed。

### ToolCall Component

ToolCall Component 声明 target 可调用的能力。它接收完整 ToolCall，执行、拒绝或报告失败，然后产生
同一 `call_id` 的 typed ToolOutput。它不编码 Provider wire item，也不直接写 canonical history。

`view!` 支持 `NativeToolCall { name, description, on_call }` 属性声明。`name` 和 `on_call`
必填，属性顺序无关；输入 schema 从 callback 的 owned `Deserialize + JsonSchema` 参数类型生成。
callback 可捕获当前 Component 的 Signal 或其他应用句柄，这些捕获值不属于模型输入。
没有业务参数的 callback 写为 `|context|`，schema 为只接受空 object 的输入；context 不进入 schema。
同步 `Result<Output, Error>` 和返回该结果的 `Send` future 均可作为 callback 返回值；
`Output` 必须可序列化。参数解码失败返回 `invalid_arguments`，不执行 callback；普通业务拒绝
应作为 `Ok` 中的结果数据返回，callback `Err` 仍为 reaction fault。
render 只绑定 callback，不执行动作；后续 render 更新捕获值，同一挂载保留原生调用记录。
动作结果进入原有 ToolOutput staging，更新后的业务状态由 Component 声明，均需后续成功提交的
Frame 才交付给模型。属性语法不改变调用调度、取消、记录归属或下一轮交付规则。

普通流式 XML 写法为 `XmlStreamingToolCall { element, description, on_open, on_delta,
on_complete, on_invalid }`。`element` 必填，至少提供一个 open/delta/complete callback；
`text` draft 默认解码为 `String`，self-closing draft 默认解码为 `()`，显式 `.decode(...)`
保留自己的 `Head` 和 `Value`。`on_open` 接收 `Arc<Head>`，`on_delta` 接收新增的 decoded
`String`，`on_complete` 在元素有效关闭并完成解码后接收 `Value`。同步 Result 和异步 Result
均可，成功返回值丢弃，应用把实际业务结果写入状态并在当前 POM 声明。

这条执行路径的 scope 明确分成三层：Component mount 保存业务 Signal 和动作诊断，prepared
render 绑定本轮 callbacks；单次 reaction 的 `RenderBindings` 持有所有普通 XML 动作共享的
strict parser 及进行中的 callback；每个 occurrence 独立处理 open/delta/complete。
简单动作标签全局唯一，按输入顺序完整 await callback 后再派发下一事件。
普通动作 parser 跳过已注册的 managed contract 标签，其余未知标签保留诊断；两类声明的标签
不得重名。混合使用时 managed contract 通过既有 `ignore_unknown_elements` 策略跳过兄弟动作。
只在 canonical admission 后处理非 Commentary 主文本，normal EOF 才检查未闭合输入和最小次数要求。
callback 的创建和 future polling 都带 action Component 的 mount/task context；显式 `spawn`
仍为该挂载的任务能力，卸载时关闭并清理。

执行运行在 Application-owned reaction task 内，普通 XML callback 不另建 managed worker。定向中断会先丢弃当前 callback future，再丢弃
后续未执行的输入；不合成完成回调、不重放、不回滚已经写入的 Signal 或外部效果。普通 callback
错误为 runtime fault，panic 原样传播；模型 XML 错误是诊断，跳过无效 occurrence 后继续独立
合法动作。诊断写入动作 Component 的 retained view，并可通过 `on_invalid` 额外处理；未知标签
等无法归属的诊断由第一个简单动作声明接收。每个动作保留最近 32 条诊断及省略数量，新一轮输入
开始后清空，下一 submitted Frame 才交付反馈。legacy `ApplicationHost` 在提交前拒绝新 callback
声明，普通 callback 使用 `Application<P>`。

需要 managed effects 的流式 XML 写法为 `XmlStreamingToolCall::<Channels> { ... }`，其中嵌套
`XmlToolElement { contract, on_open, on_delta, on_complete }`；校验与完成分开的回调使用
`on_complete_validated: (validate, reduce)`。宏按原有 typestate 顺序组织声明，属性书写顺序无关。
每个元素仍须选择完成回调，根节点仍须声明 attempt state、最终决策及 live/publication 策略。
这只是原有 streaming contract 的声明语法：reducer 的 attempt-local 状态、managed effects、
publisher 的业务提交边界和 rejection feedback 规则均不变。详见
[Streaming Tool API](streaming-tool-api-design.md)。

`#[tool]` 从同步或异步 Rust 函数生成工具定义值、参数结构和 JSON Schema；
工具名固定取 Rust 函数名，禁止 `name` 覆盖；`description` 仍可单独配置。
Unicode 函数名在调用记录和请求 JSON 中保留原值，不单独限制工具名的字节长度；Frame 和请求总大小预算仍然生效。
`NativeToolCall::new(add)` 将该值挂载为有状态 Component。每个工具实例保留最近两轮工具交互：
一轮指包含该工具调用的一次 provider response，同一响应中的多个 call/result 整组保留；尚未完成
的轮次不能淘汰。普通 render、prepare 和未调用该工具的响应不推进窗口。接纳调用时先追加
ToolCall，handler 完成后记录 ToolResult。render 输出保留窗口内的完整记录：每轮先输出所有调用，
再按调用顺序输出结果，不执行 handler，也不重复追加。reset 后重放同样保持该顺序。
工具定义和原生记录共同构成该 Component 的 projection。
Frame compiler 将这些记录与已接纳调用、staged results 对应起来，只保留一份 canonical fact；
reset 从完整 projection 恢复的工具记录也保留已提交归属，后续窗口滚动不会再次追加旧记录。
正常续接时，多个工具的线缆顺序由全局 admission 和 call ordinal 决定。
显式 reset 会从当前完整 projection 重建历史，跨工具记录按 Component tree 分组；
依赖原始跨工具时序的业务事实必须由业务 Component 明确投影。
旧轮次退出 projection 不生成删除 patch；provider 历史和 compact 由 port 管理。卸载后不再暴露
该工具，但不能删除已接纳的全局历史。取消产生的 unknown-outcome result 同样追加
到原工具实例的记录。普通业务 POM 不因此获得任意写入 native history 的能力。

`call_id` 只能标识这一次模型调用，不能保证业务重试仍使用相同 ID。有外部副作用的工具默认只能
承诺 at-least-once；需要 exactly-once 时，业务 Component 必须使用稳定业务幂等键或持久 effect
journal。Engine 的取消不能撤销已经发生的外部动作。

## 3. Rendering、Frame 与 #[diff]

### Complete projection

`Application::mount` 先读取一次 side-effect-free declaration，再执行 bootstrap reconcile。bootstrap
不创建 Frame、不调用 `submit()`，但保证 bare latest 已经有一版 committed complete projection，也让
Component mount lifecycle 可以建立 retained state。

Signal dirty 表示 Component state 比 latest committed projection 更新。dirty 不会自动 reconcile或
react；`current_projection()` 仍返回上一版完整 projection，并同时暴露 projection revision、dirty bit和
preparation checkpoint bit。一个已经prepared的snapshot发生后续Signal写入时仍保持prepared，同时标记dirty；
发布含preparation declaration的新projection在当前operation完成前为provisional。这个bit只描述已发布
projection的checkpoint，不是hook readiness，不能使未来显式`prepare()`或`react()`跳过preparation。
每个有限 fact stream 正常结算后执行 post-reconcile，使 handler 和 ToolCall lane 产生的状态
出现在下一 Frame。会话 hook 返回 `true` 时，下一 Frame 在同一 active handle 内提交。

完整projection中的全部`Instruction(System, pom)`不是普通append history。Frame compiler按node/item
render顺序拼接每个POM的top-level children，形成零或一个normalized System snapshot；结果没有child时
等价于`None`，表示clear。这里是“完整snapshot整体替换”，不是最后一个System item获胜，也不做value
dedup。System snapshot不进入canonical transcript、ordinary occurrence reconciliation或`#[diff]`。

private checkpoint保存最近一次成功handoff的snapshot。首次非空、内容变化、`Some -> None` clear和
`None -> Some`都强制Full；snapshot相等才允许继续检查Delta eligibility。Full的Component section以零或
一个normalized System item开头，随后才是ordinary reconciled items；Delta永远不携带System，表示保留
accepted baseline。prepare、Pending、pre-handoff Err都不推进snapshot；successful handoff与Frame revision
及其他commit candidate同步原子提交，post-handoff stream fault不回滚。port只应用这个Full/Delta结果，
不得从private history推断System replacement。

### 无模型历史的 prompt 导出

`RenderedProjection::render_prompt() -> Result<String, PromptExportError>` 从当前完整 typed projection
导出模型可读的 prompt String，外部模型历史固定为空。内容依次包含 normalized 当前 System、完整
ordinary POM（包括 projection 显式声明的当前 native ToolCall/ToolResult 记录）、完整 native tool
catalog 的名称、描述、参数 schema 和 strict 标志，最后追加完整当前 ephemeral prompts。它不读取
`FrameSession` 的 canonical history、staged inputs 或 provider-private continuation；业务判断需要的
过去事实必须由当前 projection 明确声明。projection 中的 provider-private extension 无法导出，返回
`PromptExportError::UnsupportedProviderExtension`。

`ProjectionSnapshot::render_prompt()` 转发到该 snapshot 的 projection，保留 latest committed snapshot
的语义。dirty snapshot 仍能导出，但可能落后于更新后的业务状态；导出不隐式 prepare 或 reconcile。
需要 fresh preparation 时，owner 显式调用 `app.prepare().await` 并处理正常退出，再读取和导出当前
snapshot。完成 preparation 不冻结后续业务写入。

导出是只读格式转换：不创建或提交 Frame、不推进 session/history、不调用模型、不执行 action。
返回值供调用方自己的模型 API 使用；模型响应的接纳、动作执行和结果反馈仍使用既有 runtime
契约。该 String 是面向模型的视图，应用代码和测试不得解析或快照它，仍应读取 typed POM、projection
和结构化工具描述。

### Component preparation

`use_preparation(factory)`是Component-owned的pre-handoff hook，不是root登记的coroutine，也不是
Component-scoped background task：

```rust
pub fn use_preparation<Factory, PreparationFuture, Error>(factory: Factory)
where
    Factory: FnOnce() -> PreparationFuture + Send + 'static,
    PreparationFuture: Future<Output = Result<(), Error>> + Send + 'static,
    Error: Display + Send + 'static;
```

render只同步声明factory，绝不执行I/O。每个显式`prepare()`或`react()`创建独立的preparation operation：
每个active `(mount generation, lexical hook slot)`在其中运行一次；rerender跳过该operation内已经完成的slot，
新mount的slot则在当前operation运行。下一次显式operation无论前一次成功、失败还是取消，都重新运行全部
active slot；所以`prepare()`之后的`react()`也会运行它们。operation完成记录不会成为跨operation
readiness cache或key。

dispatch时使用该slot当前render declaration所捕获的factory snapshot。Runtime按Component结构和hook词法顺序
识别并同步调用本wave所有未完成且已授权的factory；factory必须短小，返回future才放入`FuturesUnordered`并发poll。
该顺序不构成future完成顺序或hook间依赖。每个`Ok(())`都须通过mount verification才记录完成；只有本wave全部成功后才reconcile
Signal写入或进入Frame prepare。第一个被观察到的`Err`会drop该wave其余future并返回普通retryable preparation
fault；exit或drop operation也以drop未完成future表示取消，不增加hook的第三种返回值。另一个hook随后写Signal并改变已经完成slot的inputs，不会使该slot在同一operation重跑；
需要顺序依赖的I/O必须放进同一个factory，或由其Signal写入挂载nested Component来表达。

pre-handoff阶段最多运行16个execution waves：每一wave先render/reconcile并发现slot，按声明顺序同步调用本轮未完成
slot的factory，再以`FuturesUnordered`并发poll其future；只有全部成功后才丢弃已完成slot的新declaration并检查projection。
若先观察到error则drop该wave其余future并返回；若projection clean则立即success，否则进入下一wave
reconcile其Signal写入。只有第16个execution wave留下dirty projection时，才进行一次不得开始第17个factory
或future的final reconcile。final reconcile后必须没有unfinished hook，且丢弃unused declarations后projection
仍然clean才能success；若仍有unfinished declaration或dirty状态，返回terminal
`ApplicationFault { stage: ApplicationFaultStage::Preparation, reason:
ApplicationFaultReason::PreparationGraphUnstable, .. }`；普通preparation error返回retryable同stage的
`ApplicationFaultReason::Preparation`。两者均发生在`FrameSession::prepare()`和provider handoff之前。

factory和future都在mount fence外执行。Runtime在dispatch前authorize当前mount generation，在future完成时
verify该generation仍mounted。retired generation不能record completion或publish late Signal write；
retirement前已publish的Signal写入始终是authoritative且nontransactional，失败、取消或graph fault均不rollback
它们或外部effects。
Runtime只等待返回的future，对factory自行detached的work不提供readiness、completion或cancellation guarantee。
preparation不提供exactly-once保证；factory及其返回future必须tolerate repeated/partial execution和cancellation，
外部effects需要业务方自己的idempotency和durable deduplication。

factory或future panic仍是原始 user-code panic，不转为`ApplicationFault`。独立`prepare()`直接 unwind；
owned reaction task 保留原 payload，在观察边界恢复 unwind 并令 Application fail closed；supervised
mount-task panic 保持既有 sticky terminal 仲裁。ordinary failure和
pre-handoff cancellation均不隐式开始reaction；下一次显式operation重新运行全部active hooks。一个
`ContinuityChanged`所要求的同一`react()`内retry复用当前operation的completed slots，不重跑preparation。

legacy `ApplicationHost` / `ProviderPort`不运行Component preparation；render声明preparation时，必须在
provider execution前fail closed为`ApplicationHostFault::ComponentPreparationsUnsupported`。

### Frame boundary

public `Frame` 是一次 exact target-visible submission：

```rust
pub struct Frame {
    revision: FrameRevision,
    target: TargetIdentity,
    epoch: TargetEpoch,
    prepared_against: TargetContinuity,
    prepared_profile: FrameProfile,
    basis: FrameBasis, // Full | DeltaFrom(FrameRevision)
    submission: FrameSubmission,
    requested_context_bytes: Option<usize>,
}
```

Frame只能由crate-private validated constructor创建，并同时满足以下一致性不变量：

- `revision`内嵌的TargetIdentity和TargetEpoch必须分别等于`target`和`epoch`；
- `prepared_against.epoch()`必须等于`epoch`；`Accepted`中的revision也必须属于同一target和epoch；
- `prepared_profile`是prepare时使用的完整mount-stable profile；
- `DeltaFrom(base)`必须精确对应`prepared_against == Accepted { epoch, revision: base }`；
- base与新revision必须属于同一FrameSession namespace，且新revision sequence严格递增；
- Full可以从`FullRequired`或`Accepted`prepare。Accepted revision仍须属于同一target/epoch并作为exact
  handoff precondition，但它不必与新revision属于同一FrameSession namespace，也不约束新revision
  sequence；successful Full handoff会让port rebase到新revision。

因此port接到的Frame不会在这些重复control字段之间自相矛盾；port只需把完整precondition同自己的当前
snapshot比较，而不需要猜测哪个字段优先。

`Frame::requested_context_bytes()` 是完整当前 Component envelope（normalized System、完整
ordinary projection、完整 ephemeral prompts 和 ToolCatalog）在 diff/omission 前的 JCS UTF-8 byte length。
生产 compiler 始终提供此 advisory metadata；合成的内部 Frame 可以缺省。它不是本次 Delta payload size，
不包含 canonical replay 或 provider-private history，也不赋予 port 读取完整 projection 的能力。
这个派生计量值不进入 semantic payload meter 或 continuity proof。

`FrameSubmission` 包含本次 Full或Delta的 ordered canonical items和ToolCatalog。`replay`与
`staged_inputs`永不包含System；Full的`projection.items`至多有一个位于首位的normalized System snapshot，
缺失即clear，Delta的`projection.items`不包含System。`FrameSubmission::ephemeral()` 单独提供完整当前
ephemeral prompts，它们不在 `projection().items()` 中；port 在上述各 section 之后追加它们到本轮输入。
这个只用于当前请求的 section 不进入 canonical outbound commit。`FrameSubmission` 不包含：

- complete `RenderedProjection` 或 complete private checkpoint；
- Component Signal、closures或reaction bindings；
- diff candidate、commit receipt或mutable history capability；
- Provider response id、wire history或private compaction artifact。

`Application::set_frame_ephemeral_loader` 可在普通 Frame 组装时异步读取应用拥有的当前上下文。
loader 在 Component preparation 后、Frame 计量前运行，返回的 user/developer canonical prompts
只追加到本次 projection 副本的 ephemeral section。注册 loader 或更新其外部存储均不产生 Signal
写入、dirty、reconcile 或新 Frame，显式 `prepare()` 和 `current_projection()` 也不调用它。
同一 retained session 的 control-only context refresh 继续携带上次加载的 items，下一个普通 Frame
才重新读取；continuity retry 复用同一次加载。其他 item 类型仅记录观测并忽略。

private、non-cloneable `PreparedFrame` 同时保留 public Frame、generation-exact bindings、complete checkpoint
和commit candidate。prepare不推进任何 state；successful handoff后的同步 commit一次性推进 canonical
outbound segment、revision、complete diff baseline和exact staged ToolOutput receipt。

### #[diff]

完整 projection 中的 diff marker只是 `#[diff]` 生成的 address/template metadata，不是已经算好的 delta。
Frame compiler 使用以下稳定地址：

```text
ComponentId + mount/execution scope + node-local structural path + diff slot
```

compiler 对照 private complete checkpoint，决定一个 slot是 full、semantic delta还是omit。首次出现、
baseline缺失、mount改变或target要求Full时发送完整值；v1 non-append replay view按下一节fail closed，
不能绕过provenance要求直接生成Full。mount/execution scope改变时清空普通快照比较基线和当前scope的
provider claims，并重置diff baseline。消失的diff地址也随成功handoff离开baseline，再次出现时发送完整值。
`#[diff]` lowering产生的append-forced item始终直接提交，不参与provider occurrence claim。
这个过程不对最终渲染字符串做任意文本 diff，也不泄漏完整 checkpoint给Delta port。

原生 POM 集合 delta 将相邻同类操作合并为一个 `insert`、`remove` 或 `update` 节点，
每个节点可包含多个目标 child；操作对全部 children 生效，并保留原有顺序和重复 occurrence。
keyed remove 仍只携带目标名称及 key，insert 携带完整当前值。keyed update 对显式声明的嵌套
diff 字段递归应用其策略；局部更新的目标 child 标记 `rendering_mode=delta`，保留 key 属性，
只更新给出的字段。没有局部 delta 标记的 update child 是完整当前值并替换旧记录；未标记字段的
变化、结构变化仍回退到完整记录。若局部 patch 的标记属性与业务 key 属性同名且值冲突，
也回退完整记录，保留真实 key。没有变化的记录省略。

普通projection item默认对比同scope内上一次成功handoff的完整`RenderedProjection`，不查询累计authored
历史。相同前缀省略；长度相同且只有一个同role item变化时比较其POM，其后的相等item继续保留；
其他变动后缀先撤下旧XML，再按当前顺序发送
完整item。重复值按出现次数保留。node序列变化同样保留相同前缀并刷新受影响的后缀；node不渲染成wrapper。
XML可以输出局部patch或完整当前root；旧root消失时以旧role输出`<remove>旧XML</remove>`。
删除仅处理普通user/developer POM；ToolCall、ToolResult、assistant、provider extension及System
item的消失不生成删除patch。ephemeral prompts 不参与普通相邻快照或 provider occurrence claim，
消失不生成删除patch；它们每轮从完整当前声明直接提交。System仍走独立snapshot流程。
混合document可比较，无法稳定对齐root时撤下旧XML roots并输出完整当前document。text/Markdown变化
发送完整值，消失不输出撤回。删除POM只进入本轮submission，新checkpoint仅保留完整当前投影。
同scope的transport Full仍使用本地完整快照比较普通内容，显式`#[diff]`的target patch基线则重置。

Provider/tool来源认领独立保留：先claim同node已经认领过的provider occurrence，再claim本scope尚未
认领的provider occurrence；与上次普通快照相同的authored item不消耗新的provider occurrence。
普通authored回归满足`A -> B -> A`每轮发送，已认领的provider fact省略后重现仍不重复提交。
v1 projection没有逐item origin，因此scope改变时不能把旧provider value继续当成provenance：旧scope
累计provider outputs、checkpoint之后尚未reconcile的replay tail和staged inputs全部转入持久的
ambiguous multiset。普通item若在完成本scopeclaim后仍匹配该multiset，Frame prepare返回typed terminal
`AmbiguousProjectionProvenance`；不能省略或重复提交它。ambiguous occurrence不会被失败或无关的成功Frame
消费，后续Frame仍受同一fence约束。未来显式projection provenance可以替换这个保守fault。

### HistoryPolicy 与 canonical replay

面向编写 Component 代码的 agent 的用法见 [HELP.md](../HELP.md#business-history)，
相邻投影比较的详细规则见 [设计说明](adjacent-projection-diff-design.md)。

Component每次render完整的业务POM状态；变化字段使用`#[view(diff)]`，增长的业务记录使用
`#[view(diff(append))]`，外层通过`#[diff(slot = "state")]`声明稳定边界。Frame compiler根据baseline
选择完整值、支持的delta或omit。当前structured delta要求root有多个children且含diff slot；只有一个
history字段时变化会full-fallback。业务层不重建旧assistant回复或ToolCall/ToolResult，也不通过新的
`view!`语法声明canonical message边界。

Native tool由Component声明并处理当前call，返回绑定该call的output。private FrameSession维护
canonical conversation/tool history与待提交结果，port负责provider编码和private session state。
下一次显式`react()`提交待处理结果；tool完成本身不会自动发起下一轮模型请求。

固定同一execution scope和Component identity时，上一轮node vector为`[[A], [O]]`，
当前为`[[A, B], [O, P]]`，本轮新增`[B, P]`。之后变成`[[A, B, C], [O]]`，本轮发送C，
并对P中的XML发送删除POM；若P为纯text则没有删除输出。P再次出现时发送完整P。
完整projection的node-order展开与跨reaction累计的canonical顺序是两个不同的值；历史只追加，
POM更新不物理撤回或重排旧消息，也不通过相同内容定位某条历史消息。需要精确业务身份和集合顺序时，
由XML结构及已有diff策略表达。`#[diff]`产物沿用上一节的独立提交规则。

`HistoryPolicy` 是 crate-private pure function：它从只读 `CanonicalTranscript` 和mount-stable
`FrameProfile` 选择 replay view。它不拥有history、不提交Event、不推进revision，也不参与ToolOutput
receipt。

v1唯一合法view是`CompleteTranscript`：按原顺序包含全部committed append-only canonical items，不删除
前缀、不生成summary、不替换closed turn，也不注入provider artifact。Component-owned System snapshot不在
transcript中，它按上一节的独立、可证明规则随Full原子replace/clear。ephemeral prompts 也不在
transcript中；成功 handoff 不将它们追加为 canonical input，context reset 同样不能将它们从当前
projection 导入历史。这不放宽ordinary history replacement
或occurrence provenance。FrameSession验证pending ToolCall由本次staged ToolOutput闭合。若完整replay无法
满足Full reserve，session返回typed`CanonicalReplayTooLarge`并停止后续handoff；不能静默truncate或调用
未定义的semantic compaction。

未来canonical checkpoint/summary必须先定义显式canonical fact、覆盖区间、digest、ToolCall closure和
每个selected occurrence的origin/provenance grammar。该扩展存在后，view replacement强制下一Frame为
Full；在扩展落地前，任何non-append selected view都必须typed fail closed，不能仅凭item value猜来源后
生成Full。matching head始终只是Delta必要条件。

Provider-private remote compaction是另一类状态。它只有在对应private output完整验证并seal后才能安装，
不进入public Frame或canonical transcript，也不因后续stream fault回滚。只要port仍能合法承认head，
private compaction本身不强制Full。

### Parallel provider compaction

**所有 compaction 都是 local compaction，摘要必须使用当前模型进行普通推理。**
local 指客户端管理触发、候选校验和上下文替换；不表示模型必须运行在本机。
Native `AsyncOpenAiResponsesProvider` 默认使用 `DefaultCompactionPolicy` 在后台向普通
`/responses` 发摘要请求，沿用当前 `ModelSpec`、reasoning、provider routing、transport 和认证配置。
禁止使用 `/responses/compact`、`context_management`、`compaction_trigger` 或其他服务端压缩能力；
也不提供 server compaction 分支或 fallback。此约束同样适用于 forced compaction 和未来 runtime
checkpoint；见 [design.md](../design.md)。`with_parallel_compaction(policy)` 替换默认策略，
`without_parallel_compaction()` 关闭后台摘要；这些配置不影响独立的请求字节上限检查。
此功能只影响对应 port 的 wire window，不改变 Main/Temporary 历史归属，也不适用于 legacy port。
Temporary 禁用后台及 forced compaction，以保留固定父 prefix。

Forced compaction 是同一 native provider 的独立 opt-in：`with_forced_compaction()` 默认关闭，
且不受 `without_parallel_compaction()` 影响。它在可编码前台 Frame 的上下文估算加输出预留超过
声明容量时，先尝试一次有界摘要；低于指标、其他准备错误和 legacy port 均不触发。估算是压缩
指标，不是提交限制；没有可压缩来源、摘要失败或压后估算仍高时，合法请求继续提交。

`CompactionPolicy`（也可传 `Fn(&CompactionContext) -> bool + Send + Sync` 闭包）在 handoff 前
同步判断是否允许尝试，必须快速、有界；policy panic 原样传播。默认策略包含两项 OR 条件：

- `TokenThresholdPolicy`：`provider_tokens >= threshold`。threshold 默认为
  `floor((context_window_tokens - reserved_output_tokens) * 0.9)`，减法饱和到零。可用非零
  `token_limit` 显式覆盖，但仍限制在上述 90% 阈值以内。模型窗口必须已解析，没有未知容量的兜底阈值。
- `ContextRatioPolicy`：`requested_tokens * 10 < provider_tokens`，倍数可配置为非零整数。

自定义策略替换上述两项；也可只使用其中一个 policy。两项 token estimate 均为
`ceil(bytes / 4)`：requested 使用完整 Component envelope；provider 使用本次准备后的完整 Responses
JSON body，包括历史、私有 artifact、instructions 和工具定义。两种编码的开销不同，不能当精确 tokenizer。
策略还可读取可压缩前缀大小、必填的非零 context window 和 output reserve。缺少 requested 计量时，
比例条件不触发，token 阈值仍可触发。提前压缩不能保证一定赶在上下文增长前完成。字节估算不
等同模型实际 token 数，不因估算越过窗口拒绝请求；真实容量错误由 provider 返回。token 阈值
是启动后台计算的条件，不是等待压缩完成的阻塞屏障。

模型描述使用 `agentview::provider::ModelSpec`。用户必须通过
`ModelSpec::new(model_id, context_window_tokens)` 同时提供非空模型 ID 和当前部署的非零容量；
省略窗口无法编译，空 ID 和零容量分别返回 `ModelSpecError::EmptyId` 和
`ModelSpecError::ZeroContextWindowTokens`。已知和未知型号都没有自动默认窗口。
`ModelSpec` 的字段私有，只提供 `id()` 和 `context_window_tokens()` 只读访问；克隆时完整保留两者。

`CodexHttpV1Options::new(model_spec, tools, reasoning, prompt_cache_key)` 持有这份模型描述，
不接受裸模型名或独立的窗口覆盖值；`model()` 返回其只读引用。temperature、reasoning、
`max_output_tokens` 等请求控制仍属于 options，其中输出请求上限不表示模型的最大输出能力。
`CodexReasoning::disabled()` 明确发送 OpenRouter 的 `{"enabled":false}`；
`CodexReasoning::none()` 发送 Responses 的 `{"effort":"none"}`，调用方应选择当前 endpoint/model
支持的关闭方式。`max_detailed()` 和 options 的 reasoning `None` 保持原有线协议；`None` 不表示
明确关闭 reasoning。`with_openrouter_provider_routing(OpenRouterProviderRouting::new(only, order,
require_parameters)?)` 提供 typed OpenRouter `provider` 设置，默认省略该字段；eligible endpoints 和
preference order 保留完整 endpoint slug（包括 `/us` 等 variant suffix）。这些设置随前台、continuation
和后台/forced 摘要请求发送，并计入完整 HTTP body 的字节计量与上下文估算。
`with_dashscope_caching(true)` 选择 DashScope Responses Session 缓存，前台发送
`x-dashscope-session-cache: enable`，使用 `store:true` 和 `previous_response_id` 继续已完成的远端前缀。
DashScope 续轮与 Temporary 请求每次重传当前工具定义、tool choice 和 parallel-tool 设置。
`with_ark_caching(true)` 保持 Ark 的 JSON `caching.type=enabled` 扩展。两者共用既有 cursor、
ephemeral 和 Temporary 生命周期，最后一次 caching builder 选择提供商。默认不启用 Session 缓存。
摘要、Decision 和无可复用远端父节点的 ephemeral 请求不启用 Session 缓存。DashScope 如需关闭
思考，调用方仍显式选择 `CodexReasoning::none()`。
`AsyncOpenAiTransportConfig::new(api_base, api_key)` 只接收连接参数，transport 不持有或覆盖窗口。
默认 transport 保留 300 秒的请求总时限；`with_timeouts(connect, request, read)` 可显式设置总时限。
`with_stream_timeouts(connect, read)` 清除请求总时限，仅限制连接建立和连续无网络数据的时间。
每次收到原始响应字节都会重置 idle-read 计时；SSE 未完整的事件片段和 heartbeat 注释也计入活动，
不能因等待完整 SSE 事件而截断持续收到数据的生成。该策略同时用于 Responses 和 Chat Completions，
并随 fresh session 和 provider fork 保留；已有默认配置和 `with_timeouts` 的行为保持兼容。
provider 从 encoder 的 `ModelSpec` 派生稳定的 FrameProfile，用于 compaction 指标；窗口 metadata
不提供 tokenizer 计量，也不把字节估算变成 hard limit。
只有 ID 编码为 HTTP body 的 `model` 字段，窗口是本地 metadata。
运行示例时 `AGENTVIEW_CONTEXT_WINDOW_TOKENS` 必填，与 `AGENTVIEW_MODEL` 一起构造 `ModelSpec`。

一次至多一个 attempt。source 取自前一 accepted wire window 的因果闭合前缀，保留至少最后一项，
不能切开 call/result 或覆盖未完成输出。accepted wire window 不保留原始 ephemeral prompt，因此
background 和 forced compaction 的 source、摘要和安装后的 baseline 均不包含它；当前临时 prompt
只在前台请求的完整输入末尾追加。模型输出和工具事实仍按既有 source 规则保留。
policy-triggered background attempt 只在普通 Frame 真实
handoff 后启动，不阻塞该前台反应。forced attempt 在估算越过容量的 Frame handoff 前启动并等待；若已有
background worker，则等待同一个 worker，不复制 source 或启动第二个 worker。两种路径共用 source
fingerprint 去重，同一 accepted source 至多尝试一次。worker 不拥有 Component、canonical history、
receipt 或前台 continuation 的写能力。

forced 等待以 provider 的 `read_timeout` 为上限。没有闭合 source、worker 失败或超时、候选失效时，
保留原合法 foreground request。候选成功后只重新准备一次，压后估算仍高也继续提交。替换缓存
前缀可能增大上传体积；候选超过真实序列化字节上限时退回可编码的原请求。canonical coverage、
System binding 等真实准备错误仍拒绝。候选和原请求均不能绕过字节上限，不能静默截断。
只有 foreground request 的首次 transport poll 才安装实际选中的候选，标为 `Installed` 并同步
commit。等待中的 submit future 被取消时，worker handle
仍由 provider 持有；reset、shutdown 和 Drop 沿用统一的取消与收取规则。

摘要请求使用专门的摘要 instructions。闭合历史前缀整体编码为单条 user `input_text` 中的
`{"kind":"historical_context","items":[...]}` JSON 数据；原 role、工具调用及回执仅是数据字段，
不得作为该摘要请求的有效 developer/system 指令或工具执行项重放。引用不解析或改写 POM。
摘要指令要求省略旧输出格式和回合控制规则；用户任务所讨论的协议原文仅作为引用数据保留。
请求使用空工具列表、`tool_choice: "none"`，
`store: false`、`stream: false`，
不复用前台 `previous_response_id`。请求的输出预留为输入估算 token 数的四分之一（向上取整），
最多 4096，且不超过声明窗口的 token 数。摘要输入的字节估算不构成请求拒绝条件；真实字节
上限和 provider 返回的容量错误仍生效。
摘要提示词引导模型用 `{"schema":"agentview.context-summary.v1","facts":["事实陈述"],"open_items":[]}`
组织任务事实与待办。这只是模型侧的摘要格式指引，应用不解析此 JSON、不按字段、业务结束标记
或正文内容新增拒绝条件，也不依赖端点支持额外的 structured-output 参数。
候选沿用原有 completed response、非空 assistant 文本及体积缩减处理。reasoning 不进入候选，
API 工具调用、refusal、服务端 compaction 产物和不完整结果仍按原有协议处理。
客户端为原样文本加历史摘要标识，包装成普通 assistant
上下文项；它不成为 canonical 事实、不派发为 ProviderFact 或 Component action。
候选必须严格缩小原输入前缀的 JSON bytes，不以引用包装后的体积作为分母。
摘要是有损推理结果，不能承诺逐字保留全部历史事实。
worker 完成仅生成候选；后续 `submit()` 非阻塞收取已结束的 worker，以候选替换仍匹配的前缀，
再拼接**当前**最新 tail。前缀替换、reset 或 System binding 变化使旧候选无效。原 canonical coverage
proof、pending calls 和 receipt 保持原有语义，Full recovery 仍须验证精确 coverage 与 instructions。

准备候选不修改 accepted state。前台真实 handoff 才安装，随后正常同步 Frame commit；pre-handoff
失败或取消保留兼容候选供重试，post-handoff fault 不回滚已安装窗口。同一来源不重复尝试；普通压缩
失败通过 monitor 报告并保留原前台窗口。后台 HTTP 有独立请求/响应字节限制与超时，
摘要输入 bytes/4 仍只是估算，不把估算超窗转为本地 hard limit。

`parallel_compaction_monitor()` 返回无 payload/credentials 的状态观察句柄，区分 Running、Ready、
Installed、Discarded、Failed 和 Cancelled。通知可能合并，Ready 不表示已经交付给模型，也不主动驱动
reaction。reset 立即撤销旧任务安装资格并 abort；后台句柄保留至收取或 shutdown join。worker panic 在
下次 submit 或 shutdown 收取时保留原 payload 传播；Drop 只提供 best-effort abort。

配置示例和完整说明见 [parallel-compaction-design.md](parallel-compaction-design.md)。这一功能只压缩
provider wire window，仍不改变 `CompleteTranscript`、canonical hard budget 或 runtime replay policy。

### Budget closure

`FrameProfile` 在一个Application mount期间稳定：

```rust
pub enum ContextWindow {
    Tokens(NonZeroU64),
    NotApplicable,
}

pub struct FrameConstraints {
    pub max_frame_bytes: usize,
    pub max_component_bytes: usize,
    pub context_window: ContextWindow,
    pub reserved_output_tokens: Option<u64>,
}
```

每个 `ReactionPort` 必须在 `declare().profile().constraints.context_window` 明确声明容量。
模型 provider 使用 `Tokens(NonZeroU64)`，表示当前模型和部署的有效窗口；`NotApplicable` 仅用于
Debug、External、Skill/Plugin 等不直接调用模型的 target，不能表示未知模型容量。
模型 provider 必须要求调用方随 model 显式配置容量，不通过 model name 或内置表自动补值；
port 声明由模型配置派生，transport 不拥有或覆盖窗口。
声明的容量在 mount 期间稳定，修改容量和修改其他 profile 字段一样必须重新 mount。

`max_component_bytes` 是complete Component projection加Component-declared ToolCatalog的authoring
envelope；`max_frame_bytes` 是整个stable canonical `FrameSubmission` payload的hard limit。二者使用同一
versioned meter：RFC 8785 JSON Canonicalization Scheme（JCS）的UTF-8 byte length。

```text
ProjectionSubmissionV1 {
  items: [CanonicalInputItemV1],
}

ToolCatalogEntryV1 {
  name: non-empty UTF-8 string,
}

ComponentEnvelopeV1 {
  version: 1,
  projection: ProjectionSubmissionV1,
  ephemeral?: ordered current ephemeral prompts,
  tools: [ToolCatalogEntryV1],
}

FrameSubmissionV1 {
  version: 1,
  replay: ordered canonical replay items,
  staged_inputs: ordered mandatory inputs,
  component: ComponentEnvelopeV1,
}
```

`ProjectionSubmissionV1.items`按Component render顺序扁平化ordinary items；Full在它们之前放零或一个
normalized System snapshot。Full携带shared reconciliation后的self-contained Component segment：
`replay + staged_inputs + component`整体不依赖旧delivery checkpoint即可解释，但replay/staged已经表示的
provider-output occurrence不会在Component section重复。raw complete projection始终保存在private
checkpoint；`max_component_bytes`计量normalized System snapshot、完整ordinary projection、完整
ephemeral prompts 和ToolCatalog。`component.ephemeral` 为独立有序数组，空时省略，Full 和 Delta
均携带完整当前值。它不是 retained replay，不包含 tool records，也不参与 canonical outbound commit。
Delta携带compiler已经lower完成的full/delta ordinary items且不携带System，omit项不出现；node identity和
diff address保持private。port不得再次对这些section做semantic dedup或System replacement inference。
`CanonicalInputItemV1`使用canonical transcript的versioned tagged encoding。sealed `AssistantText`沿用
既有编码并省略默认status；interrupted text显式编码`status: "interrupted"`，不能伪装成sealed output。
ToolCatalog按name的JCS string comparator升序排列，重复name非法；数组顺序是meter的一部分，port不得
重排后再解释`canonical_bytes()`。

Component meter包括version、projection/tool字段名、非空时的ephemeral字段名与数组、容器和ToolCatalog；
Frame meter包含当前 ephemeral prompts，也包括version、三个section字段名和全部容器。
identity、epoch、revision、prepared-against和basis是fixed-size structured
control metadata，不进入semantic payload meter。JCS object key排序，causal/tool arrays保持规定顺序。

Full reserve按exact公式验证。将使用actual CompleteTranscript replay和actual staged inputs的候选Full中
`component`替换为JSON `null`：

```text
full_non_component_bytes = len(JCS(candidate_with_component_null)) - 4
required_full_bytes = full_non_component_bytes + max_component_bytes
required_full_bytes <= max_frame_bytes
```

mount先对空transcript/staging验证；每次TextDelta、ToolCall和ToolOutput admission用候选完整state再次验证，
Delta也必须证明hypothetical next-Full成立。prepare最后验证actual JCS bytes。checked arithmetic失败、零值、
Component limit大于Frame limit或初始reserve失败都是typed invalid-profile fault。

port随后独立校验private artifact及真实wire bytes。Native OpenAI ports 对完整有效上下文按
`ceil(bytes / 4)` 估算，结合 `reserved_output_tokens` 和声明窗口触发压缩；估算超指标不会
拒绝 foreground、Temporary、Decision 或独立摘要请求。模型实际容量问题由 provider 返回，
不能把估算值当成真实 token 使用量。canonical Component/Frame 和 transport request/response
byte limits 继续作为 hard limit，超限返回 typed fault；任何一层都不能静默 truncate。

## 4. Target declaration 与 handoff

`TargetDeclaration` 是幂等状态快照：

```rust
pub struct TargetIdentity(NonZeroU128);

impl TargetIdentity {
    pub const fn new(value: NonZeroU128) -> Self;
    pub const fn get(self) -> NonZeroU128;
}

pub struct TargetDeclaration {
    identity: TargetIdentity,
    continuity: TargetContinuity,
    profile: FrameProfile,
}

pub enum TargetContinuity {
    FullRequired { epoch: TargetEpoch },
    Accepted { epoch: TargetEpoch, revision: FrameRevision },
}
```

Application在mount时固定opaque `TargetIdentity`和`FrameProfile`。相同snapshot的重复`declare()`完全
幂等，不推进state，也不会仅因调用次数使PreparedFrame失效。identity变化或profile变化fail closed；
同一identity内epoch只能单调推进且不得复用。切换Provider account、Skill session或Plugin parent必须
创建新的Application，不能继承旧canonical history。

每次成功校验declaration都会同步推进private `highest_observed_epoch`，即使后续prepare或submit在handoff前
失败也不回滚。后续较低epoch必须在render和submit前fail closed；successful handoff另行推进committed
delivery epoch，这两个水位不能合并。

Frame携带target identity、epoch、exact `prepared_against` continuity、完整`prepared_profile`和basis。
port在real delivery前重新校验当前snapshot。Full也不能绕过precondition：从
`Accepted(epoch, R1)` prepare的canonical-rebase Full若遇到当前`Accepted(epoch, R2)`，必须确定未交付地
返回`SubmitFault::ContinuityChanged`；profile变化返回`SubmitFault::ProfileChanged`。
Runtime最多重新declare/reprepare一次；continuity再次变化则返回typed unstable-continuity fault。

### Poll-level cancellation contract

`Ok(stream)` 是唯一public handoff proof，不增加public commit、AcceptedFrame或declaration nonce：

```text
submit poll -> Pending          Frame确定尚未handoff
submit poll -> Ready(Err)       Frame确定尚未handoff
submit poll -> Ready(Ok(stream)) Frame已经handoff
```

第一个可能造成real或ambiguous delivery的poll必须在同一个poll返回`Ready(Ok(stream))`；跨过boundary后
不得再次返回Pending。Application在同一个outer poll紧接着执行同步、已预验证、不可失败的private commit，
两者之间没有`.await`。boundary后的HTTP status、断流、receiver断开或其他fault只能由stream yield。

drop一个返回Pending的submit future必须是零handoff、零FrameSession commit、零receipt consumption。
drop一个已经成功返回但尚未poll的stream属于post-handoff，不回滚outbound segment或diff baseline。
调用 `reaction.interrupt()` 导致 owned operation 取消时，handoff前后都保留其他 reaction 的可用性，handoff决定
哪些state已经成为权威事实：handoff前candidate不commit；handoff后保留已commit Frame、已接纳facts、已完成
ToolOutputs、Component/Signal写入和外部副作用。当前callback、reaction-owned lanes和provider stream按该顺序
drop且永不resume或replay；open assistant text保留为`Interrupted`，每个尚未完成的已接纳ToolCall物化一个预留的
`Tool execution was cancelled; its outcome is unknown.` ToolOutput。取消不会自动发起下一reaction；只有下一次
显式`react()`才重新declare，并接受兼容`Accepted`、更高epoch `FullRequired`或terminal fault。direct panic和
supervised task panic都不属于cancellation且不得发布fallback recovery；caller catch user panic后仍必须丢弃
Application。丢弃 Reaction handle 或 waiter 不触发这一取消路径。

External/Skill adapter可以先异步reserve outbound queue capacity；取得permit后必须在crossing poll同步
send并返回Ready。boundary是owned transport/queue不可撤回地接受Frame，不是下游业务callback最终读取。

## 5. 一次 reaction

```text
1. synchronous admission allocates ReactionId and fixed Main/Temporary kind; starts owned task
2. port.declare() -> identity + continuity + stable profile
3. validate fixed target/profile and monotonic epoch
4. serialize an operation-scoped Component preparation on the shared tree
     -> synchronous render/discover active declarations in structural/hook order
     -> invoke each unfinished `(mount generation, lexical slot)` factory once
     -> concurrently poll the wave's returned futures; first observed error drops the rest
     -> after every slot succeeds, reconcile their Signal writes
     -> early success only when clean with no unfinished hooks
     -> after a dirty sixteenth execution wave, one final reconcile without a 17th dispatch
     -> complete projection + exact bindings
5. FrameSession.prepare(...)
     -> select and validate canonical replay view
     -> lower #[diff]
     -> close staged ToolOutputs
     -> validate admission closure and exact budgets
     -> private PreparedFrame
6. acquire submission permission against application exit; port.submit(public Frame)
7. Ready(Ok(stream)) -> synchronous infallible FrameSession commit
     -> bind ApplicationId + ReactionId + the handed-off FrameRevision
     -> create fresh independent streaming contract attempts with this source
8. run one fact/lane pump
     -> validate fact
     -> precompute the optional admitted root ProviderEvent
     -> commit canonical fact
     -> dispatch event
    -> dispatch selected structured text to direct XML callbacks in source order
    -> broadcast selected structured text to independent managed contract workers
     -> committed ToolCall starts its lane immediately
     -> poll active lanes while awaiting raw handlers or streaming work
9. valid terminal + normal EOF -> drain remaining lanes
10. finalize direct XML callbacks at normal EOF; decide managed contracts and settle their effects
    -> unresolved effects retain workers and keep waiter Pending until explicit recovery or shutdown
11. post-reconcile Component state
12. await port.next_session_frame(), arbitrated against interrupt, exit, and task panic
     -> true repeats steps 2-11 with fresh preparation and bindings on the same owned lane
     -> false finishes the active handle
13. publish checkpoint/temporary continuation; release execution slot; resolve ReactionOutcome or fault
```

默认 hook 使一次 reaction 在一个有限 Frame exchange 后结算。会话 port 可在同一 handle 内
继续后续 Frame；每个 Frame 都完成上述交付与结算步骤。pre-handoff failure 不推进该 Frame 的
candidate state；post-handoff HTTP、stream、handler 或 lane failure 保留已经 handoff 的 input、
已经接纳的 fact、Component 写入和外部副作用。continuity retry 只重复该 Frame 的 declaration、
Frame prepare 和 submit，不重复第4步；会话的下一 Frame 则重新执行第4步。

### Managed streaming contracts

`XmlStreamingToolCall::new::<Channels>(identity)`为每个contract在每个Frame exchange中创建独立parser、State、
诊断和effect ledger。同一contract内的所有element共享这些状态和有序sequence；不同contract可以声明
相同标签。重复element只在同一contract内构成declaration fault。旧`StreamingXml`和
`.contract(...).empty_element(...)`继续使用原有shared-route parser。

canonical admission之后先运行既有raw handler，再把保留output key和phase的内部text sidecar广播给各
contract；Commentary不进入新parser。`TextSealed`只校验完整文本，真实provider EOF才运行各contract的
`finish`。各contract独立Accept/Reject，业务Reject不撤回另一个contract的发布。新managed Live通道是
上面普通副作用规则的显式补充：只有注册receipt的效果由框架执行confirm/rollback；它不回滚canonical
history、普通Signal写入或任意未登记的外部副作用。

worker持有进行中的apply、publish和settlement，丢弃 Reaction waiter 不取消这些操作。定向中断流时，
所有仍在解析的contract进入abort；EOF后的发布恢复保留各contract已确定的结果。所有worker清理完成后
Application执行post-reconcile，再释放至多一个合并的后继reaction请求。取消清理完成后可重新使用
对应 reaction；无法确定的效果保留该 reaction 的 fence 和执行位，waiter 保持 Pending，调用
`recover_streaming_attempt()`继续处理；其他独立 reaction 可以继续。后置reconcile失败保留fault；恢复不会重跑已完成的拒绝
回调。完整API和恢复报告见[streaming-tool-api-design.md](streaming-tool-api-design.md)。

## 6. ProviderFact 与 canonical admission

port返回的是history可以直接接纳的ordered fact，而不是只有UI含义的event：

```rust
pub enum ProviderFact {
    TextDelta {
        output: ProviderOutputKey,
        phase: Option<AssistantPhase>,
        delta: String,
    },
    TextSealed {
        output: ProviderOutputKey,
        phase: Option<AssistantPhase>,
        text: String,
    },
    ToolCall {
        output: ProviderOutputKey,
        ordinal: u64,
        call: ProviderToolCall,
    },
    Decision {
        output: ProviderOutputKey,
        decision: ProviderDecision,
    },
    ReactionCompleted {
        primary_text: Option<ProviderOutputKey>,
    },
}
```

`ProviderOutputKey` 是Frame-local、provider-neutral identity。`ProviderFactStream`的yield顺序也是
canonical publication顺序：一个key的first fact固定其output position；后续交错facts保持该position。
如果Provider wire以不同顺序完成output，adapter必须在yield前buffer/reorder，不能把private arrival order
泄漏成不确定的canonical history。一个fact最多投影出一个Component event：

| Fact | Canonical admission | Component event |
|---|---|---|
| `TextDelta` | append partial | `TextDelta` |
| `TextSealed` | validate accumulated text and seal | none |
| `ToolCall` | register completed call and ordinal | `ToolCall` |
| `Decision` | commit sealed batch-correlated answers and validate JSON/typed question contracts | `Decision` |
| completed with `Some(key)` | validate sealed primary output | derive `TextComplete` from sealed text |
| completed with `None` | validate no-primary-text completion | none |

Runtime对每个fact执行`validate -> precompute event -> canonical commit -> dispatch`。Event不得先被
Observer或Component看见，之后才写history；handler fault不回滚已经commit的fact。

terminal/ordering grammar固定如下：

- 一个output key标识一个lifecycle；first fact固定kind和canonical position，同一key不能在text、
  ToolCall和Decision之间复用；
- text lifecycle可以包含多个delta和一个seal；所有fact的AssistantPhase必须exact相同；没有delta时
  `TextSealed`可以作为first fact并直接建立sealed text；
- seal恰好一次并校验accumulated text，seal后不能再delta；
- 每个ToolCall key只出现一次，ordinal在ToolCall facts中唯一且严格递增；private/non-tool output可以造成
  gap，ordinal不能直接当Vec index；
- v1最多一个non-commentary text lifecycle；存在时primary key必须引用它，不存在时必须是None；None允许
  tool-only或empty completion，不伪造空文本；
- ReactionCompleted恰好一次且是最后一个fact。duplicate completion、post-terminal item、unknown/unsealed
  primary key、open text和normal EOF without terminal都是protocol fault。

公开OpenAI provider使用Responses API；Chat Completions保留为私有兼容实现。
Built-in target capability在v1仍可比公共fact grammar更窄。内部Chat Completions target当前是text-only：
非空`ToolCatalog`必须在handoff前typed reject，上游返回tool call也必须作为terminal upstream rejection；
这不表示Responses或公共`ReactionPort`失去ToolCall能力。`FrameCapabilities`分别声明native tool calls、
text delta output和decision能力；Chat当前不声明native或decision。能力在mount期间固定。

Qwen Realtime port 声明 semantic delta、native tools 和 text delta 能力。普通 Delta 沿用
上轮 WebSocket，先校验 replay 后缀与服务端已保留的输出事实，再交付 staged inputs 和当前
Component 变化。文本模式通过 Full 建立新连接并发送完整观察。取消、断流和 ephemeral 请求
默认释放对应文本连接，下一次从新 epoch 的 Full 恢复。

文字调用方可显式用 `QwenRealtimeProvider::with_retained_text_conversation()` 保留包含 ephemeral
上下文的会话。每个 Frame 仍通过 `session.update` 交付配置与标准系统说明；新增 user item 和
staged native tool receipt 经各自 ACK 后起答，已有 user/assistant 历史不重复发送。
ephemeral 上下文仅在本次响应有效，SDK 记录实际创建回执的 item ID，响应终态后逐项删除并
等待相应 ACK，再保留同一 WebSocket。该选择不改变 `Application::prepare()` 的无模型请求行为，
也不要求普通多个输入共用 Reaction：各输入仍可分别 `react(false)`，native 工具续轮仍走原 Frame。
删除拒绝、错误 ACK 或断流只使这个已生成回答的连接失去连续性；本次输出正常结算，下一正常
输入沿原有新 epoch / Full replay 路径交付，不重放该条已接受输入、不增加业务重试。

`subscribe_session_id()` 提供最近一次真实 `session.created.session.id` 的 watch 订阅，可在 provider
移入 Application 前保存，按每次输入的结算记录该 ID。它在连接关闭后仍保留最后值，仅作实际使用
会话的观测，不证明当前连接存活。新握手会以服务端返回的新 ID 更新；同一 ID 连续出现需结合
握手计数与 item/response 关联验收。默认文本端口及两个音频模式的既有连接语义不因该 opt-in 改变。

`with_audio()` 启用长会话。宿主追加 16 kHz PCM16 并通过 `commit_input()` 划分话轮。
port 在收到提交确认并交付本轮 Frame 后请求生成。原生工具结果与 XML 操作反馈驱动同一
Reaction 提交新 Frame，由 port 请求后续生成。生成结束后仍接收用户转写，并在 `finish()`
后等待未完成的转写。媒体消费端可读取类型化事件和有界的完整服务端 JSON 事件流。
ephemeral 输入作为临时对话项随本轮发送，生成结束后按服务端 ID 删除并等待确认。
语音会话的连续性依赖远端已提交的媒体，若后续 Frame 要求 Full，port 在 handoff 前拒绝。

`QwenRealtimeVoiceApplication` 挂载专用于 Qwen Realtime 的语音 Component。该 Component
声明 `FrameCapability::RealtimeAudio`，运行时在交付前检查 provider 能力。宿主把 16 kHz
PCM16 音频块和静音交给 Component 的有界入口。PCM 不属于 POM 或 Frame 的 canonical replay。
port 交付当前 Frame 并收到其配置和输入回执后，才向 Smart Turn v2 转发音频。Qwen 自动判句、
提交和起答。该次回复的 canonical 输出沿用当前 exchange 的 FrameRevision，媒体事件携带 Qwen
response ID。正常 `response.done` 之后重新准备并交付下一 Frame，函数输出通过该 Frame 回传，
随后由 port 请求续答。流式音频独立投递，文本和工具在该次回复完成时才进入 canonical history。
应用可显式配置 `QwenRealtimeProvider::with_context_only_tools(names)`，让指定原生工具仅交付回执和
当前 Frame：Smart Turn v2 中，本批 staged input 全部是这些已知 canonical ToolCall 对应的
ToolResult 时，仍按原 call ID 发送真实回执并等待 ACK，但不因该工具批次发送 `response.create`。
混合普通工具、未知调用或非工具输入保留普通续答；文本及 manual audio 模式保持原行为。
等待原工具响应的 correlated text caller 在回执 ACK 后以原 response ID 和实际正文正常结算。
该选项不改变调用执行、历史留存、失败处理，也不抑制独立的下一次用户输入或显式回应请求。
被插话取消的回复结束当前 exchange，并在同一个连接上交付下一 Frame。Component 可以通过
语音 handle 请求取消指定回复，provider 拒绝只返回给请求者，后续音频和回复继续处理。
会话开始后保留 `#[system_once]` 快照。需要随下一 Frame 更新的说明由普通 developer projection
声明，并以会话项交付。修改 `#[system_once]` 会要求 Full Frame，而已有语音会话无法重放远端媒体。
语音 Application 监听 Signal dirty 通知，在会话运行期间刷新本地 projection。若渲染会变更 Component
挂载，刷新留到正常的回复结算边界，使当前 Frame 的回调保持可用。下一帧照常执行 preparation、
编译和交付，声明了 `repeat` 的内容按每帧的交付规则发送。

`DoubaoRealtimeVoiceApplication` 使用火山引擎 Seeduplex 全双工 WebSocket。它沿用同一语音
Component 输入、播放和转写接口。创建会话后复用连接，下一 Frame 的完整系统和 developer
说明或工具目录变化时发送 `session.update`，收到确认后继续发送麦克风 PCM。收到
`response.function_call_arguments.done` 后，port 将调用交给当前 Frame 的工具绑定，将该批
已提交的结果按 `call_id` 回传给同一响应。服务端识别到插话或确认 `response.canceled`
时立即停播，port 丢弃旧回复的尾部输出，等待 `response.done` 后结算 Frame。

两个语音 Application 返回的 handle 均支持 `speak_text(text).await`，供应用提交可信的服务端
问候或通知。成功表示进入有界队列，不表示已经播出或得到上游确认。请求不会取消当前回复，
麦克风仍可持续送入 PCM；当前回复或已开始的用户输入优先，排队通知在正常结算和下一 Frame
配置完成后发送。空文本、超过 64 KiB 的文本或已有八条排队通知只拒绝这条新请求。
Seeduplex 使用 `speech_text_buffer.commit` 直接合成给定文本；Qwen 通过最新临时 user 文本项要求
只朗读通知正文、不调用工具，等待该项的 `conversation.item.created` 确认后调用 `response.create`。
它仍属于模型生成，不能保证逐字一致，回复结束后删除临时指令。可明确归属该可选通知的创建拒绝
或五秒确认超时只丢弃该通知，保持语音会话。用户语音先于起答到达时优先处理用户输入，并清理
已确认的临时通知；迟到确认仅用于清理，不重发已丢弃的通知。
通知是 provider 的实时输入，不额外提交 Frame，也不改变 `next_session_frame()` 和真实
`response.done` 的边界；模型回调仍归属于实际已交付的 Frame。需要在后续模型上下文保留的
通知业务事实应由 Component 继续声明。

### Frame 能力与结构化 Decision

`FrameCapabilities`在既有semantic delta之外独立声明`native_tool_calls`、`text_delta_output`和
`decision`，语音 Component 还要求 `realtime_audio`。完整当前Component projection汇总`FrameRequirements`；`FrameSession::prepare`在handoff
前验证requirements是capabilities的子集。缺失能力返回可恢复的明确准备拒绝，零submit、不推进
revision/history/diff baseline或消费tool receipts。后续显式操作可以在组件声明改变后重试。
semantic delta仍是传输优化，不支持时可以Full，并非业务能力缺失。

NativeToolCall要求native tool calls。显式`ProviderEvent::TEXT_DELTA`订阅要求text delta output；
已有`ProviderEvent::TEXT`不要求本轮一定存在delta。XML parser可以从sealed/complete文本补齐未观察
后缀，因此XML声明不自动要求delta；complete-only provider上的回调发生在最终文本到达后。

`Decision`是provider-neutral built-in。`Decision { name, question, on_result }`和
`Decision::new(name, question).on_result(handler).build()`声明同一种具名问题。普通Component的
视图、System、历史和ephemeral共同构成Frame的有效观察，是唯一state来源；Decision不再另收
context、全局instruction、调用方request ID或任意输出schema。Noul、Choice、Score的类型决定各自
的NoulAnswer、ChoiceAnswer、ScoreAnswer，业务无需Deserialize或JsonSchema来定义问题语义。

Frame汇总所有具名问题为一个DecisionDeclaration，内部生成DecisionBatchId；重名或无效问题在
Frame准备期返回可恢复拒绝，允许修正声明后显式重试。每次Full/Delta都交付完整问题目录，参与Component/Frame/wire/token预算。原生端每次
获得完整有效观察，不能只把Delta片段当作state。问题的instructions及criteria属于独立questions
lane，不把当前问题目录重复嵌入state，也不从渲染后的POM反向解析问题。handler和typed decoder
保持mount-local，冻结在实际提交的Frame bindings内；迟到输出不能用最新render的同名问题解码。

NoulAnswer保留“是”的概率，ChoiceAnswer保留选项及可选概率、confidence，ScoreAnswer保留从0
开始的有序criteria连续位置及可选分布，不自动阈值化或取整。业务enum映射和结果结构组合在本地
完成，不追加模型调用。Frame可以包含多个独立Decision；Decision输出模式仍与主动native/XML
actions互斥，被动observer及普通POM可以共存。

Provider从已提交Frame绑定batch ID，将完整答案包归一化为独立封口的Decision fact。共享admission
验证batch关联、output key、重复及terminal语法，并逐题验证答案类型、候选项和数值范围。
单题refusal、缺失或非法答案分别形成Refused、MissingResult或InvalidAnswer，不吞掉其他有效题；
未知题保留UnknownQuestion反馈。整包JSON或envelope错误属于reaction协议故障。真实完整输出先
进入canonical history，再派发含逐题outcomes的事件。Decision key不与text/tool key复用，不充当
primary text；decision-only terminal的primary_text为None，ReactionCompleted仍恰好一次。

各组件暂存其具名问题的outcome，在正常completion调用on_result(context, QuestionOutcome<Answer>)，
EventContext复用实际application/reaction/frame身份。transport/observation/handler故障仍由Reaction
返回；和既有handler一样，回调不提供整个reaction的事务保证。system1::judge(provider,state,question)
将显式state渲染为普通视图，并挂载同样的Decision，在独立fresh Application中驱动一次reaction。
等待ReactionOutcome::Completed及consuming shutdown后才向调用方发布成功；取消waiter也必须移交
唯一Application owner执行cleanup，不发起修复或确认调用。

普通Responses Provider将共同问题声明编码为Responses输入及Provider内部生成的answers schema，
保留普通native/XML/text Component行为。独立System1Provider只接System1Options，将Frame完整有效
观察编码为state，将问题目录编码为questions，调用OpenRouter POST /api/alpha/decisions或TypeSafe
兼容POST /api/v1/systemone。两种Provider复用HTTP、认证、预算及观测，保留各自的wire协议。原生
成功响应是完整JSON；Responses使用自己的SSE。两者均经相同admission和组件事件交付结果。
Responses中的概率是模型估计，不承诺与Jev校准一致。

System1仅声明decision能力，不声明native tool calls或text delta output；缺失能力在提交前拒绝，
无问题的普通输出模式也在原生HTTP前明确拒绝。两Provider的Decision模式均禁止后台/forced
compaction或其他额外模型调用；上下文估算越过指标仍使用当前完整观察直接提交，不因估算拒绝。
Temporary 同样保留固定父 prefix，不为估算越界改写父上下文。真实字节上限和 provider 错误仍生效。
fresh_session复用连接池和observers，
创建新target与空history。Responses沿用自身prompt cache选项；原生协议没有对应cache key/TTL字段，
仅记录实际cached_tokens，不发送Responses专属选项。第一版不实现结果缓存。见[System 1 guide](system1.md)。

异常EOF、stream fault或reaction future drop不能依赖adapter再yield Abort。Runtime的RAII canonical
guard独占一份已经验证的transaction buffer；每个可见TextDelta发布前，buffer中对应item已经是
`AssistantTextStatus::Interrupted`，seal只原位改成`Sealed`。正常完成或Drop只做不可失败、无重新验证的
buffer归还，因此secondary admission ledger损坏也不能丢弃已发布tail。partial只有在exact interrupted
replay可以通过admission budget时才能发布，port lowering必须把interrupted状态编码成target可理解的
assistant text加中断边界，或fail closed。

### Required port-private causal state

reasoning（encrypted或plaintext）、remote compaction和某些protocol correlation虽然不进入public fact或canonical
transcript，却可能是下一次合法wire continuation必需的因果artifact。port必须按provider output顺序
seal/abort并保留它们。未sealprivate output可以丢弃；已经seal的artifact不因随后stream fault回滚。

Responses-compatible provider的`reasoning_text` delta/done和content-part事件属于private reasoning
lifecycle，不产生public assistant text或触发Component action。port校验item identity、streamed text和
sealed content的一致性，在`output_item.done`保留plaintext content及provider format用于后续wire replay；
`response.completed`只能reconcile已seal的内容，不能替换它。

port只有在具备content-independent recovery strategy并仍保留其required private state时，才能推进epoch
并声明FullRequired；declare阶段不证明某个canonical Full payload合法。收到exact Full后，port才在
crossing poll前联合验证canonical payload、required private state、wire bytes和token limit。required
artifact丢失后只能执行provider-defined、已验证的stateless rebuild，或fail closed；generic Full不是
万能恢复。request scratch、cache hint、SSE framing和connection state等disposable state可以重建。
如果opaque compaction可能覆盖replaceable System instructions，它的recovery proof还必须绑定生成时的
normalized System snapshot；System change/clear不能仅凭ordinary canonical prefix相同就复用旧artifact。

## 7. ToolCall lanes

ToolCall 使用独立的 per-call lane：

- lane key是`call_id`；
- fact完整校验并写入canonical history后才dispatch/start lane；
- lane启动后fact stream pump立即继续；不同call lanes可以并发；
- 同一lane和所有history mutation严格保序；
- lane result按call identity隔离，ToolOutput按Provider ToolCall ordinal staging；
- valid provider terminal和EOF后，Runtime等待所有已启动lanes完成；
- 下一Frame必须闭合当前全部pending ToolCall，不能先提交无关input。

ToolOutput不是ProviderFact。handler完成时它只进入FrameSession staging；下一次successful Frame handoff才
把它作为outbound canonical input commit。local prepare或pre-handoff submit failure不能消费receipt；
successful handoff只消费一次。

Provider stream与active lanes必须在同一个pump中并发推进，不能先读完整stream再启动tools。后续断流或
终态校验失败不会撤销已经完成的ToolCall副作用或已经组装的ToolOutput。

## 8. 应用编排与 frontend

### Default run and manual scheduling

公开单步接口返回 Application-owned `Reaction` handle，不另增 public Reactor trait 或 Frame scheduling stream。
`Application::run()`是默认固定循环；组件在`use_preparation`中等待timer、channel、CLI request或parent
invocation：

```rust
let run_result = reactor.run().await;
// Stop and acknowledge business-owned resources here.
let shutdown_result = reactor.shutdown().await;
let reason = run_result?;
shutdown_result?;
```

`reactor`是持有`Application<P>`的变量，不是另一个runtime类型。`run()`等待已有 Main 后，逐轮执行
`react()?.await`；每轮先等待组件准备，再完成一整个structured reaction。Signal dirty、Provider EOF、读取latest和command名称都不会自动
触发reaction。外界发送业务输入即可，不需要额外发送reaction demand。准备hook的factory按声明顺序同步
调用，返回future在同批中并发poll；全部成功后才继续，首个被观察到的错误会drop其余future。

手动单步和现有demand集成仍可显式控制`react()`调用时机；固定`run()`不等待或消费demand。入口任务必须
保留输入，让取消或失败后的preparation重试复用同一业务输入；多个hook的准备条件是AND，任选一个事件到达
则由一个业务入口汇总。`run()`返回后，owner先收尾业务资源，再consuming `shutdown()`。

| Integration | preparation or explicit driver waits for | ReactionPort handoff |
|---|---|---|
| Autonomous Agent | timer、policy、external request或Component demand | model transport accepts request |
| Skill reaction | explicit invocation | owned observation queue accepts Frame |
| Plugin | parent-agent invocation | plugin protocol accepts Frame |

Plugin多parent由外层registry持有多个独立Application。一个port不能切换parent identity并继续使用旧
FrameSession。

### Component entry and demand

high-level application frontend只有一个普通、无root props的Component definition：

```rust
#[component]
fn chess_agent() -> Component {
    // use_signal, provider-event handlers and Component-scoped async primitives
}
```

启动配置由root closure捕获或向普通子Component传props；低层`ComponentHost<Props>`仍可保留显式props
embedding API。root不返回framework completion/program类型，也不需要`ChessApplication`、
`ComponentAgent`或`ApplicationReducer` trait。业务reducer是普通函数，由handler调用并写Signal。

使用旧式demand调度的集成可以保留mount-fenced Component-to-driver channel，但它只表达“至少需要一个
更晚turn”。固定react循环使用preparation和独立exit能力，不需要这个channel：

```rust
let reaction = use_reaction_request();

// A handler or Component-owned task first publishes its state, then requests
// at least one later driver turn.
state.set(next)?;
reaction.request()?;
```

- demand在driver真正wait前后都sticky，不丢通知；
- 多个尚未满足的demand可以coalesce；
- handle绑定mount generation，旧mount不能唤醒新mount；
- 先写Signal再request，下一Frame必须包含该state；
- `request()`不重入当前reaction，也不直接render或submit；
- 没有Application orchestration capability的低层Host调用该hook时触发Component contract panic；render
  candidate不publish。

`use_reaction_request()`只返回这一项capability；不能恢复`use_loop()`或让Component直接控制通用host
lifecycle。

### Skill / CLI frontend

stdin/stdout binary 的默认入口是 `StdinApplication::run(root).await`，在 Tokio runtime 内运行并
返回 `std::process::ExitCode`。例如 chess binary 只启动无参数的业务 root：

```rust
use agentview::component::execution::StdinApplication;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    StdinApplication::run(app::chess_application).await
}
```

框架 runner 持有 CLI 解析、stdin framing、stdout 交付、stderr diagnostics 和 Unix daemon lifecycle；
daemon 内部的 Application owner 持有 ingress、自动 preparation loop、view rendering 和 cleanup。
session/connection 元数据由 runner 提供，业务 root 不接收 transport props。业务 root 显式声明唯一
`use_wait_for_command()`，root 与子 Component 在 `view!` 中声明动作。
默认 stdin 连接在等候输入前立即请求 prepared projection 并交付首个 Full view；空 stdin 的 EOF
不再追加一次重复观察。`StdinApplication::run_with_options(root, StdinApplicationOptions {
idle_refresh_interval: Some(Duration::from_secs(1)), })` 可开启正间隔的 idle observation；
`run(root)` 的默认 options 不轮询。idle observation 通过同一连接和普通 preparation barrier
读取当前状态，业务 Component 可在 `use_preparation` 载入外部状态。它不调用 Action、不清除 feedback，
与动作批次串行，并复用 native Frame cursor；无变化的空 Delta 不输出 stdout wrapper。idle refresh
取消等候输入的 future 时，必须保留已收到的字节和独立的 100 ms framing deadline；不取消执行中的
动作，不自动重试已提交请求。
stdin driver 在队列请求到达后才开始 preparation；先保留请求，普通 hooks 完成后再绑定当前 wait
mount 并 dispatch，避免提前读好状态后在输入 barrier 等待造成一次请求的滞后。批内剩余动作保留
同一队列项，每个动作重新 preparation，仍不允许其他请求穿插。等待 ingress 时同样响应正常退出及
Component task panic；shutdown 会明确关闭尚未绑定 mount 的保留请求。通用 `Application::prepare`
的 hooks / wait 顺序不变。

保留的 SkillPort frontend 与 reaction exchange 分开：

```text
agentview                       -> latest committed projection
agentview <subcommand> <args>   -> typed Component operation, then latest projection
explicit reaction invocation    -> Application<SkillPort>::react()
```

latest只读，不render、不submit。typed subcommand可以更新Signal并按需要发出driver demand，但它本身不是
ProviderFact，也不隐式开始reaction。只有明确的reaction invocation进入SkillPort exchange；delayed act
必须绑定active adapter ingress generation。stream结束或drop后late act明确返回stale，不能进入下一轮。

Plugin message遵守同一reaction-local stale fence；correlation属于adapter protocol，不恢复public core
`FrameId`。

`Action { name, description, content, enabled, on_call }` 由 core 像 NativeToolCall 一样在 Component 树遍历时收集，
并由根 Component 唯一的 `use_wait_for_command()` 显式声明消费边界；子 Component 只声明动作，
嵌套 wait 在 render 时拒绝。成功 render 的命令绑定进入本轮 `RenderBindings`；
未采用的节点不登记，失败候选树不发布，重名在等待输入前拒绝。Application 通过
`CommandInput::channel` 和 `mount_with_commands` 持有每个实例自己的 ingress。prepare 的普通 hooks
到达 fixed point 后，wait hook 接收一个保留请求；Runtime 用最新成功 render 的 callbacks dispatch，
把 callback outcome 和 wait feedback 写入 Component state，再 reconciliation 后返回完整 projection。
callback 的执行 scope 是当前 preparation operation，业务 Signal 与命令 task context 属于其 Component
mount。callback 支持同步结果和 async future，创建与 polling 都进入其 mount task scope。取消
preparation 会保留尚未执行的 pending request 和已完成的 outcome；正在执行的 async future 被丢弃，
下一次准备将其报告为 `Interrupted`，不重放，已发生效果不回滚。显式 preparation 失败清理当前请求。
`enabled: false` 在调用前返回 `command_disabled` 及当前 view，不执行 callback；其他业务合法性由
callback 判断。回调返回值进入 action feedback 和程序接口的 result，框架不解释其中的 bool 或业务成功字段。

Action 的 callback 输入结构体以 `Deserialize + JsonSchema` 声明 JSON 解码和可发现的 input schema。
无业务参数 callback 写为 `|context|`，只接受空 object。stdin envelope 为
`{"action":"move","input":{"uci":"e2e4"}}`；框架按本轮实际挂载的动作名路由并执行 typed 解码。
未知动作、错误类型等普通输入错误返回 feedback 和当前 view，不阻止下一次有效动作。callback
返回错误仍遵循运行时失败规则。业务作者不维护独立 descriptor 常量、parser catalog 或 NoInput 类型。
action feedback 由普通 Component 通过 `view!` 声明，只在外层设置稳定的 `#[diff(slot = "command_feedback")]`，
内部字段不做局部 diff。完整快照相等时省略；批次变化时发送完整的新批次，不发送 insert/remove patch。
同一 native Frame 中的全部动作结果一起保留；成功 handoff 后，下一帧的结果整批替换上一帧，不再按最近 N 条截断。
render、prepare、提交前取消和提交失败不推进这个边界；观察保留上一批结果。
保留的 action feedback 完整提供动作名称、错误码和正文；callback 结果保留完整 JSON，拒绝诊断保留
原文，没有框架字符串或字节截断。`CommandResponse` 同样保留原始调用及完整 outcome。向模型提交时
仍遵守既有 Component / Frame 和 Provider 的 wire / token 预算；超限必须显式拒绝，不能静默截短。

这里的去重属于 native Frame 的成功交付路径，不等于 Component 只 render 一次。
普通 Action 按 prompt placement 汇总到稳定的 `action_catalogue`，调用协议只展示一次；`actions` 由
原生 keyed diff 按 `name` 比较。未变条目省略，删除只发送 action 名称，不重复旧描述、schema 或协议。
无参数动作以 `input="{}"` 展示；有参数动作保留完整 `input_schema` 与现有 typed 解码。
可选 `content: XmlNode` 携带结构化选择元数据；空 description 不展示。业务始终声明完整当前动作集合，
不维护交付标记。native model ToolCatalog 是独立 section，仍完整携带。固定上下文应与动态状态分成
稳定节点，以免统计变化重发说明。
feedback 是整批快照，不对 records 使用 keyed 增删 patch；内容相同的不同动作结果仍分别保留。
无新动作的 Frame 保留最近非空批次且可省略未变交付；成功 handoff 后的第一条新动作才替换旧批次。

`CommandSender::observe()` 通过相同 preparation barrier 请求 prepared projection，不调用业务 callback，
不增加 action feedback。观察和动作请求都受取消、关闭与队列规则管理。stdout 由前台 adapter 输出
准备好的 view；stdin 结束只关闭前台输入，daemon 持有的 Application 和业务状态继续存在。
`CommandSender::feedback()` 通过相同队列将输入诊断保存在根 wait 声明的反馈区域，返回 prepared view；
诊断错误码和正文完整保留，观察保留诊断，下一动作清除它。

自定义 transport 使用 `StdinApplication::mount(root)` 嵌入 Application owner：内部配置 ingress 和 port，
持续驱动 `prepare()`，不提交 Provider Frame。必须在 Tokio runtime 内调用且根必须声明 wait。
`submit_frame(Vec<CommandCall>)` 将整批动作作为一个队列请求接纳，按序执行，批末才渲染并返回最终 view；
程序接口的 `result` 是按输入顺序排列的 `{action, ok, result}` 数组。普通 typed input、未知动作和
disabled rejection 各自保留结果并继续后续动作；callback runtime fault 仍按原失败规则处理。
非空批次开始时明确开启新的 feedback batch，保留整批 outcome；空批次等同 observe，不清除反馈。
每次 preparation 推进批内一个动作并刷新 callback 绑定，但整批结束前不消费其他队列请求，
因此其他动作批次或观察不能穿插。`submit` 保持单动作完整 JSON result 和 view 的返回格式，
作为独立的一项批次；`observe` 只返回 view；`feedback` 返回输入错误及 view。response 的 `ok`
表示 dispatch 是否全部成功，不解释业务 result。取消 submit 或 submit_frame waiter 不取消 driver
中已接纳的动作或剩余批次。已完成 response 先于下一 preparation 的 fault 交付；输入通道关闭时
join driver 仲裁原始 panic。`shutdown()` 在调用时请求退出，其独立 owner 完成 Application cleanup；
取消或不 poll 返回 waiter 都不取消 cleanup，必须 await 后才能向外确认关闭。

标准 stdin runner 为同一前台进程保留一条 daemon 连接。每条连接拥有独立的 private `FrameSession`，
对整批执行后的最终 projection 编译一次：首次 Full，后续使用既有 Frame 的 Delta / omission 规则。
普通 POM、Action schema、System snapshot、`#[diff]`、`repeat` 和 `ephemeral` 都复用同一 compiler，
不另做文本 diff。未变 context/schema 可省略，状态更新及该批全部 feedback 仍交付；stdout 每批只有
一个 `<view>`，不额外输出直接 action_result。公开 `StdinApplication::mount` 的方法继续返回完整
快照，`StdinResponse.result` 仍供程序接口使用。
baseline 在该连接响应写入成功后才 commit；写入失败关闭连接，不重放已接纳的业务动作。
新的前台进程拥有自己的完整初始交付，多个 reader 共享业务状态但不共享已读基线。
stdout 的 System 内容是数据，不具有 provider 的 role authority。System 快照用
`<system_snapshot>` 显式替换，移除时输出 `<system_snapshot />`；System 变化可触发
编译器 Full 及其历史 replay。`ephemeral` 只控制该连接编译器自身的历史留存，不能清理
外部 agent 的工具调用历史。stdin 挂载的交互动作使用 `Action`，不支持 provider 原生工具。
具体 authoring 示例、输入输出和能力边界见 [command feedback delivery](command-feedback-delivery.md)。

标准 runner 的 CLI 提供 daemon 管理和本地 history 读取：`start` 幂等启动或连接并返回当前 view；默认 stdin 动作隐式启动；
`status` 返回运行中的 view 或 stopped 状态，不启动 daemon；`stop` 在 Application 清理和 socket
释放之后返回最终 view 及停止确认；`restart` 返回新会话 view；`help` 描述使用方式。无输入也能观察
当前 view；默认 stdin 连接会在输入前立即交付。stdin 接受多个顶层 action JSON object，允许 object 跨行，不要求 EOA 或 `actions` 外层。
长连接批次必须以换行（`\n`）结束。每次收到新字节重置 100 ms idle interval；输入空闲 100 ms、
buffer 以换行结束时，将它作为一帧提交并继续读取；分帧不检查 JSON 是否完整有效。
换行本身不立即提交；没有末尾换行时，完整 JSON 也继续缓存。EOF 无须换行，立即提交尾帧；
空 buffer 不产生帧。确定换行加空闲或 EOF 边界后，才解析整帧 JSON 和 envelope；不完整 JSON、
JSON 语法错误或 envelope 错误使该帧全部拒绝，返回输入反馈并清空 buffer，后续输入开始新帧。
同帧的完整前缀也不能提前执行。
包络解析全部成功后才进入动作执行，普通 typed/unknown/disabled rejection 不阻止批内后续动作。
每帧 stdout 只有一个 view 并在输出后 flush；同一连接后续 view 可以只包含变化内容。默认 socket 为
`$XDG_RUNTIME_DIR/agentview-<executable-name>/socket`，回退到
`$HOME/.cache/agentview-<executable-name>/socket`；`--socket PATH` 覆盖该位置并选择独立会话。
chess_cli 的目录名为 `agentview-chess_cli`。关闭前台 stdin 不终止 daemon。runner 只有在 Application
cleanup 完成并释放 socket 后才确认 stop；已提交但响应失败的动作不自动重试。
生命周期请求与动作串行处理；尚未结束的 async action 会阻塞后续 stop/restart，可能使其 transport
超时而 daemon 仍然运行。当前 runner 不提供越过动作队列的取消通道。

标准 runner 分别保留前台 stdio history 和 daemon request/result history。前台层自动为每次 stdin
interaction 和 `start` / `status` / `stop` / `restart` 调用创建唯一的本地 run ID。这份原始字节记录
属于前台调用，不属于 daemon 或某个业务会话；不同 socket 的调用
可以保存在同一 binary 的 history root，`session.json` 记录该次调用的 executable、socket、invocation、
进程、起止时间和退出状态。默认位置为 `$XDG_STATE_HOME/agentview-<executable-name>/history`，
未设置时回退到 `$HOME/.local/state/agentview-<executable-name>/history`；每个 run 独占子目录。
`stdin.raw`、`stdout.raw`、`stderr.raw` 保存该次前台实际读取或交付的原始字节；`events.jsonl`
记录有序事件、绝对时间、相对耗时，以及各段字节的 stream、offset 和 length。事件顺序表达 runner
观察到的 I/O 顺序，不恢复调用者 write 边界或业务事务边界。POM 在记录层保持不透明，不反向解析。

`history` 列出最近 20 次 run；`history latest` 或 `history ID` 按事件顺序显示指定 run 的
stdio。读取只访问本地文件，不连接或启动 daemon，不 dispatch 动作，不重放副作用，也不创建记录。
`help` 和内部 daemon 同样不产生前台记录。生命周期调用各有自己的 ID，停止后查看交互应使用
interaction ID，不能假定 `latest` 仍指向该交互。缺少完成记录表示 run 尚未结束或被中断，不能据此
推断动作失败。stdio history 独立于 canonical history、FrameSession baseline 和业务持久化；
它保留当时交付的 Full / Delta 字节，不提供会话恢复或动作重试。

daemon 层为每次持有 socket lock 的 daemon 生命周期创建独立 session ID，覆盖该生命周期内所有
客户端连接和多次前台调用。默认位置为同一 application state root 下的
`daemon-history/SESSION_ID`，包含 `session.json` 和 `events.jsonl`；metadata 记录 executable、
socket、daemon pid、起止时间和结束原因。全局 event sequence 表示记录顺序，`connection_id` 和
`request_id` 标识连接与请求；中央执行队列另以 `execution_index` 记录实际处理顺序，不能把客户端
到达时间或各连接输出时间当作执行顺序。请求中的可选 `cli_run_id` 是客户端提供的关联信息，
不参与执行授权或排序。前台 metadata 的 `daemon_session_ids` 记录收到响应的 daemon 会话；
一次 `restart` 可关联旧会话的 stop 和新会话的 observe。客户端、daemon 和 history reader 可以
使用不同的 `XDG_STATE_HOME`，只有实际找到匹配记录时才提供本地 raw history 路径。

`request_accepted` 必须持久化后才能入队，`execution_started` 必须持久化后才能 dispatch。
成功执行后的 `execution_completed` 保留完整 `StdinResponse`，包括 `ok`、完整 JSON result 和
prepared projection 的完整 view；它在各连接的 private Frame diff 之前记录，不以某条连接的
Delta 作为共享会话历史。`execution_failed` 保留执行错误；它不承诺已开始的业务副作用被回滚。
队列关闭或 stop 后清理的已接收请求若确定未执行，则记录 `request_not_executed`。
只有已接收记录、缺少执行终态的请求仍是结果未知，不能根据客户端断开或缺少回包推断没有执行。
缺少 session 的 `finished` 只表示未记录生命周期结束，daemon 可能仍运行或被中断，不否定此前
已持久化的执行结果。

执行结果与投递结果分别记录。`delivery_written` 仅表示响应字节全部写入 socket，不确认客户端
已读取；其 `response_error` 可说明写出的是错误响应。`delivery_failed` 记录 socket 写入失败，
不覆盖此前的执行终态，也不触发动作重放。正常 stop 的执行完成在 Application cleanup 成功后
记录；socket 释放和停止确认仍遵守既有生命周期约定。daemon 等待连接处理收尾后才记录
`finished`，因此 stop 响应与 session 结束事件是不同的事实。

daemon history 在挂载 Application 前创建。接收或开始执行的记录失败时不 dispatch 该请求；
业务执行后持久化结果失败则明确报告副作用可能已经发生，并停止继续处理业务请求。recorder
写入失败后拒绝继续追加，避免在不完整 JSONL 后追加事件；后续动作也必须通过执行前的记录检查。
响应失败、history 失败和前台超时都不自动重连重放已提交的请求。这些记录提供诊断事实，不是
业务数据库事务、会话恢复或动作重试协议。

`history --daemon` 列出最近 20 个 daemon session；`history --daemon latest` 或
`history --daemon SESSION_ID` 连续显示指定生命周期内所有连接的请求、执行和投递事件。读取
同样只访问本地文件，不启动 daemon、不执行动作、不创建记录。viewer 从结构化事件取出完整
view 作为不透明文本显示，不解析 POM 或修改任一连接的 baseline。读取忽略末尾尚未写完的 JSONL
记录，保留之前完整事件；history ID 必须限制在对应 history root 内。

调用者先读取初始 view，再一次写入完整预期批次及末尾换行，等待该批反馈的 view 后再写下一批。
开启 idle refresh 时，外部状态变化也可无输入地主动交付 view；观察保留既有反馈，新的 action batch
反馈标识该批次的响应。Application 看不到调用方的
write 边界；两次写入若未等回包且间隔小于 100 ms，可能合成一帧。在任何换行后停顿超过 100 ms，
仍可能拆开原本预期的批次，包括多行 object 内部。100 ms 只用于输入分帧，不限制动作执行时间。
框架不对 stdin 输入、socket 请求或响应另设固定字节上限，也不截断 action 输入、结果或 view。
连接空闲等待下一请求首字节没有 10 秒限制；首字节开始后的请求读取、请求发送及响应传输
各有 10 秒 I/O deadline。前台等待应用排队和 async callback
完成、直到收到响应首字节，使用独立的 5 分钟 deadline。响应开始后仍须在 10 秒内完整传输。
前台等待超时或被用户中断不会取消、回滚或重放已接纳的动作；重试前应先检查应用当前状态。

这些通用行为实现在 `src/component/execution/stdin.rs` 及其 `stdin/cli.rs`、`stdin/daemon.rs` 模块；
`examples/chess_cli/main.rs` 只调用 runner，`app.rs` 与 `game.rs` 保留业务声明和棋局逻辑。
增量交付前的原始输入输出和 native Frame captures 保留在
[command feedback current captures](examples/command-feedback/current/README.md)。

保留的 `CliCommand { command, enabled, on_call }` 仍支持选择业务 subcommand 的 adapter。
`Command::definition()` 导出同一 typed descriptor 的 CLI 元数据与输入校验；`CommandParser` 根据
descriptor 列表提供 argv/stdin 解码、请求校验和 help。parser 不执行 callback，也不拥有 stdin、
socket 或 Application。CLI catalog 描述 binary 能识别的命令，当前可用动作仍由成功挂载的 Component
树决定。纯 stdin Action 不依赖该 descriptor catalog，也不需要 clap。

### Declarative provider event handler

Provider event handler在`view!`外声明；`view!`只描述完整projection。目标authoring shape是：

```rust
use_provider_event_handler(ProviderEvent::TEXT, move |_context, event| {
    let state = state.clone();
    async move { state.set(reduce(event)) }
});
```

selector决定callback接收的typed Event；callback每次调用创建一个Future。Runtime完整await Future；returned
error作为当前reaction handler fault，callback invocation或Future panic原样向caller传播。

mounted handler identity是`ComponentId + HookSite + MountGeneration`，跨reaction retained；每次render
generation派生一次private binding。successful rerender原子更新callback capture；abandoned render保留旧
slot；unmount删除slot。旧binding不能dispatch到新mount。公共API不暴露`EventInput`、
`EventListener::observe`、listener identity/version或DOM bubbling/capture。

### Event provenance

`Application::application_id()`、`ComponentHost::application_id()` 和 Component 内的
`use_application_id()` 返回同一稳定的 `ApplicationId`。独立 mount/fork 创建新 identity；同一 host
重新 render 或 remount 不改变 owner identity。该 hook 表示当前 view 的接收方，不改变事件来源。

provider handler、native tool、XML callback 和命令 callback 以 `EventContext` 为第一个参数；
无业务参数的 callback 写为 `|context|`，正常 reaction completion 同样接收 context。context 由
runtime 注入，不进入模型工具参数的 JSON Schema。`#[tool]` 声明的普通可调用函数保持业务参数签名，
其 NativeToolCall adapter 接收并保留来源。

context 提供 `application_id()`、`reaction_id()`、`reaction_kind()`、`frame_revision()`、`event_id()`、`source()` 和
`caused_by()`。模型事件绑定实际成功 handoff 的 FrameRevision；pre-handoff continuity retry 保持同一
ReactionId 和 Main/Temporary kind，采用最终成功提交的 revision。native source 保留 call_id、output key 和 ordinal；XML
source 保留 contract attempt、occurrence 和 sequence。一个派发事件的 multicast handlers 收到相同
EventId；不同事件使用不同 EventId。host/command 事件没有虚构的模型 reaction、kind 或 Frame。

context 是 owned value，业务代码将其 move/clone 到 future、任务或结果记录中；异步完成、失败和恢复
保留创建时来源，不读取“当前 reaction”来重写它。仅在正常 EOF 和 actions settle 后派发 completion；
取消不合成成功 completion。identity 为 process-local metadata，不是跨进程 durable ID、授权或业务
版本校验 capability。caused_by 只记录框架已知的派生关系，不自动推断任意跨应用业务因果链。

多个 Application 可以使用相同 Component 并共享外部业务 store，各自保留 mount、Signal、history、
provider continuation 和工具协议回执。A 的事件更新 store 后，B 渲染该结果仍应保留 A 的 context；
B 自己发起的新 reaction 使用 B 的来源。业务 store 决定并发准入、通知和反馈可见范围。共享写入本身
不提交 Frame；接收 Application 的下一次 submitted Frame 才将当前 state/feedback 交付模型。

同一 Application 的异步 Reaction 使用上述 EventContext；Main 和 Temporary 共享 ApplicationId，
handle、事件、工具、恢复和中断使用同一 ReactionId。每条流保留独立 admission、parser 和工具协议状态，
模型记录按主线或临时 lineage 选择。来源与交互契约见
[parallel-reactions-design.md](parallel-reactions-design.md#7-eventcontext)。

### User panic boundary

Runtime不把Component root/render、provider-event handler、legacy event listener、native tool handler、legacy
streaming decoder、engine observer或usage observer的user-code panic转换成typed fault或吞掉。owned reaction
task 为跨任务传递而保留原始 payload，并在第一个观察边界 `resume_unwind`；不复制 payload，
也不通过ErrorBoundary恢复旧Application。正常返回的`Result::Err`仍按各自typed contract处理。

render candidate、hook topology、listener declaration和task factory仍遵守commit-before-publish；panic unwind时未发布
candidate由RAII丢弃。这只证明candidate未publish，不构成对任意user side effect、共享`Arc`或live Signal mutation
的rollback保证。caller若自行catch，必须丢弃该Application以及可能被这次调用触及的可变user资源；继续复用它们
超出Runtime contract。owned reaction 捕获边界令 Application terminal，不能恢复业务执行；这不提供状态隔离或回滚。

panic unwind期间Runtime不得再次进入任何user callback或observer；RAII cleanup只销毁reaction-local资源。
因此panic路径不保证发送terminal/cleanup observation，原panic payload优先。

普通callback的production panic interception仅用于不能自然跨栈传播的runtime/ownership边界：Tokio把spawned task panic编码为
`JoinError`，supervisor取回原payload并在outer driver boundary调用`resume_unwind`；Drop catch只允许在正在销毁的
future/reaction上仲裁primary payload。两者都不得转换成业务`Result`或恢复被处理对象。workspace不覆盖Rust默认
`panic = "unwind"`profile；未来`extern "C"`边界若存在，必须阻止unwind跨ABI且不能冒充业务恢复。

新的managed streaming worker同样跨越ownership边界：它暂存decoder/reducer的原始panic payload，在
receipt清理确定后向原调用方或下一次恢复边界`resume_unwind`，不会把原始panic替换为普通业务诊断。
原等待方消失时payload仍由worker保留。只有显式managed adapter和拒绝continuation采用其专用故障契约：
adapter future panic保留预先记录的operation并按不确定结果恢复，`on_rejected`的error/panic成为terminal
adapter fault。这不扩大普通Component callback的panic恢复范围。

本节冻结的是frame-driven Component/Application Runtime及上面列出的callback。legacy `AgentTurnObserver`的
post-commit fire-and-forget contract不在本次Phase 8中暗改；它若迁移到同一panic policy，必须先引入可在outer
boundary取回panic payload的supervised observer owner，不能从Drop启动callback或丢弃Tokio `JoinHandle`。

### Component-scoped async lifecycle

Component通过三种不同生命周期的primitive拥有业务sidecar；它们不属于Provider transport，也不属于一次
reaction barrier：

```rust
pub fn spawn<F>(future: F) -> Result<(), SpawnError>
where
    F: Future<Output = ()> + Send + 'static;

pub fn use_future<Factory, F>(factory: Factory)
where
    Factory: FnOnce() -> F + Send + 'static,
    F: Future<Output = ()> + Send + 'static;

pub fn use_coroutine<Message, Factory, F>(
    capacity: usize,
    service: Factory,
) -> Coroutine<Message>
where
    Message: Send + 'static,
    Factory: FnOnce(CoroutineInbox<Message>) -> F + Send + 'static,
    F: Future<Output = ()> + Send + 'static;
```

- `spawn`用于一次性工作，只能从已经commit的provider-event handler、`use_future`/`use_coroutine` task或
  其nested task调用；render期间或没有Component task context时返回typed `SpawnError`；
- `use_future`是lexical hook。每个mount只调用一次factory并启动一个future；同一mount的rerender不重启，
  新render传入但未使用的factory被丢弃；
- `use_coroutine`也是lexical hook。每个mount只启动一个service，并跨rerender保留同一个bounded typed
  sender。`capacity`是mount-time配置；`send(message).await`提供backpressure，stale/closed rejection归还
  原message；
- bootstrap和后续mount使用相同规则：完整projection和hook topology commit后立即注册task。注册本身不poll
  Component future；supervisor随后异步执行；
- 第一次task注册把supervisor绑定到当前Tokio runtime identity；后续start、retire、monitor wait和shutdown必须
  在同一runtime执行。foreign runtime不能向原actor排队；首次检测到identity mismatch就同步fence为`Closed`、
  关闭retirement waiter并在handoff前失败。owning runtime关闭导致actor future被drop时，RAII finalizer执行同一
  fail-closed transition。`react()`、blocking demand wait和nonblocking demand take都在读取或消费driver state
  前经过同一个outer-boundary arbiter；`Closed`不能返回`Ok(false)`或`Ok(true)`，也不能继续declare、render或submit；
- unmount先关闭该mount的Signal、demand、handler、spawn和coroutine capability，再abort并await全部owned
  tasks；只有retirement完成后才能发布replacement projection并提交引用新mount的Frame。永久stale authority
  属于mount共享的`MountFence`：registration持有该fence直到`Start`入队，unmount先invalidate同一fence再发送
  `Retire`，所以要么`Start`排在`Retire`之前，要么根本不会发送。core mutex串行化发送，actor单一FIFO receiver
  保留该顺序；retirement完成后core/actor只需删除临时claim，不保留历史`ComponentId` watermark；
- task正常完成不dirty、不request demand、不render、不submit。需要新turn时task先写Signal，再调用自己捕获的
  `ReactionRequest::request()`；
- framework不接管task的普通Result，也不显式`catch_unwind` user future。Component future在内部处理业务成功/
  失败并写自己的Signal；Tokio task boundary把第一项未捕获task panic作为`JoinError`交给supervisor，后者保留
  原payload，并在当前正在poll或下一个可用的outer driver boundary直接`resume_unwind`。如果当时
  没有active driver，payload保留到下一次`react()`、driver demand wait或integration driver调用；
- `react()`和两个driver demand入口在返回任何既有terminal classification前，必须再次仲裁尚未消费的task
  panic。fresh payload优先于其他更早存在的typed terminal；payload已经传播后，后续调用只返回
  task-panic terminal fault，不能二次unwind。最终仲裁之后才发生的panic由下一outer boundary传播；
- supervisor观察panic后同步发起sibling abort，但不能把sibling drain或destructor完成作为开始unwind的前置条件。
  unwind前Application进入terminal；caller若主动`catch_unwind`，后续API只允许确定fail closed，不承诺复用。
  caller随后若consuming shutdown该terminal Application，shutdown仍要join已经abort的tasks并等待destructor，
  再返回terminal fault；这不能反向阻塞最初的unwind。

hook order/kind是commit topology的一部分；`use_future`、`use_coroutine`与其他hook发生order、kind或count
drift属于Component contract panic并直接unwind，candidate不publish，已commit mount和tasks保持不变。
`use_resource`/`use_action`需要额外的
reactive result与重复action policy，当前不属于本协议。

## 9. Unsupported ToolCall

正常Frame只暴露当前Component tree声明的tool capability。即使target返回没有可用Component的ToolCall，
Engine也不能伪造ToolOutput，更不能发送包含裸pending call的下一Frame。

处理规则：

1. 完整ToolCall先进入canonical history并登记pending；
2. Runtime查找matching ToolCall Component；
3. 未声明tool返回`unsupported_tool_call`；
4. 已声明但本轮无binding返回`tool_binding_missing`；
5. handler正常返回但无ToolOutput返回`tool_output_missing`；
6. 普通reaction中lane future返回错误、取消或执行设施失败时返回`tool_lane_failure`；定向 interrupt 则按下节
   物化unknown-outcome fallback；user handler panic直接unwind；
7. fault后不得提交下一Frame，open history不能作为合法wire input；
8. pending call不得通过丢continuation、Fresh、context reset或插入无关input绕过；
9. 无法回答的call终止当前logical target session。

可表达的工具业务失败应由ToolCall Component产生明确失败ToolOutput；基础设施失败才中止reaction。

## 10. 取消、失败与 remount

取消发生在handoff前时，drop Pending submit future不推进任何state。取消发生在handoff后时：

- 先drop当前callback future，再drop Runtime拥有的pending lane futures，最后drop fact stream；
- 保留已经handoff的input、已经接纳或seal的facts和已经组装的ToolOutputs；
- recovery guard把open public partial标记`Interrupted`，并为每个未完成的已接纳ToolCall物化exactly one
  `Tool execution was cancelled; its outcome is unknown.` ToolOutput；
- port按自己的guard处理已经seal或尚未seal的private output；
- 保留取消前成功的Signal写入和不可逆外部副作用；
- callback和lane future一旦drop就不resume、不replay；
- Application保持ready，但不自动retry、Full或开始下一reaction；外部driver显式调用下一次`react()`后，port必须
  声明兼容`Accepted`、更高epoch `FullRequired`或terminal fault；
- direct/supervised panic不走上述cancellation recovery且不物化fallback；catch user panic后仍不得复用Application。

port fault、Component handler returned fault、lane returned fault和terminal fault必须带明确stage/reason；
user panic不分类为fault。清理完成是终止
条件的一部分；fact stream、handler future和reaction-owned lanes不能遗留到下一轮。Component-scoped
long-lived tasks属于mount，正常reaction结束不取消；unmount或Application teardown时必须cancel并await。

`Admission(Budget)` 会中断本轮剩余工具执行，并使用上述取消清理保留已完成的结果、
为已接纳但未完成的调用补齐 unknown-outcome 回执。host 必须先交付这些回执才能 reset context；
已经执行的工具不得重放。此规则不适用于 unsupported call、binding fault 或 lane returned fault，
这些错误仍按第 9 节阻断后续 Frame。

每个持有Application的production integration必须提供consuming async shutdown；普通Rust `Drop`只允许作为
emergency best-effort abort，不能证明cleanup完成。External shutdown在API调用时立即把唯一owner移入专用cleanup
task：先cancel并join active reaction、取回Application，再fence mounts并abort + await全部Component tasks。
正常路径还须 await port 的后台任务清理。
丢弃shutdown waiter不取消这个cleanup owner。CLI/daemon只能在该cleanup完成后回复shutdown成功；typed cleanup
failure回复错误，不能先ACK再Drop state。Agent、Skill或Plugin在形成production Application owner时必须复用同一
lifecycle contract，crate-private port role本身不是Application owner。

Component remount创建新runtime identity。旧canonical facts不撤回；新identity作为新projection node参与
后续reconciliation。旧mount的handler、lane、Signal、task和demand handle不能写入或唤醒新mount。

## 11. Observability

### Component prompt byte profiling

`RenderedProjection::render_prompt_with_sources()` 与 `ProjectionSnapshot` 的同名方法
返回当前完整导出 prompt 及其 byte source map。来源在 typed projection 渲染时记录，
不得反向解析 prompt、插入身份标记或改变 POM 文本。runtime 保留显式 Component parent 关系，
以及 normalized System 各 block、native tool definition、Decision question 的声明 owner；
不能通过拆分 identity 字符串推断 parent。框架 role heading 与共享 separator 单独标识，
手工构造且无 owner 的 catalog 项标为 unattributed。

`RenderedPrompt::profile_bytes()` 直接返回 `PromptByteProfile`，无失败分支，精确统计
UTF-8 bytes。Component self bytes 来自它自身的 source spans；inclusive bytes 通过显式
parent 累加后代的 self bytes，不能再次相加作为总量。Component self bytes 加 framework
和 unattributed bytes 等于 `total_bytes()`，也等于完整导出 prompt 的 UTF-8 字节长度。
没有输出内容的 Component 仍保留零用量行；原有 byte source map 可继续定位任意范围的来源。

此诊断只度量当前完整 projection 的导出视图，不是实际 Full/Delta Frame、canonical history、
provider wire request 或 provider-reported usage。读取与 profiling 不 prepare、不 reconcile、
不提交 Frame、不推进 diff baseline；dirty/prepared snapshot 语义保持不变，既有预算检查不变。
无需额外 feature 或 tokenizer。离线示例通过
`cargo run --no-default-features --example prompt_profile` 运行。

### Runtime and provider observers

Observer观察与Engine相同的因果顺序，但不拥有或修改state。至少记录：

- reaction identity、TargetIdentity、epoch和FrameRevision；
- declaration结果、Full/Delta basis和handoff boundary；
- ProviderFact/output ordinal与lane/call identity；
- input submitted、partial committed、item sealed/aborted；
- handler/lane started/completed和ToolCall pending/closed；
- canonical budget与provider wire gate accepted/blocked；
- terminal stage、reason和cleanup outcome。

Fact不得先被Observer或Component看见、之后才commit canonical history。Provider的
`response.completed`只表示adapter terminal frame已经校验，不能记录成整个history或reaction commit。

Native Responses 的 `with_observer` 观察精确、有界的请求和响应 body，不包含认证 headers。
本地编码或预算拒绝在 handoff 前产生 `RequestPreparationFailed`，附带无 payload 的分类、
可取得的真实 wire bytes 与估算 token 数、配置窗口/预算、Full/Delta basis、压缩基础和状态。
没有形成完整 body 时计量字段为 `None`，不能以猜测替代；诊断持久化失败仍返回原始准备拒绝，
同时关闭该 provider session。请求连接失败的 `TransportDiagnostic` 只提供 phase、
`is_connect`、`is_timeout` 和 elapsed milliseconds，不携带 URL 或底层错误字符串。

Qwen Realtime 在既有 server-event subscription 发布本地 `agentview.provider_error` 和
`agentview.transport_terminated`；它们不发送给模型，不要求开启完整 wire capture。每次连接尝试在升级前分配
connection ID（握手失败也可关联）；会话、当前已接纳 response 与导致错误的 source event/response/item 分别关联。
HTTP、WebSocket、JSON 等实际错误以私有 `thiserror` source 保留，在现有 payload-free Fault 映射
之前生成诊断；公开订阅结束时保留首次实际错误的分类，而不是统一改为 StreamTransport。
诊断投影不包含认证、URL 或正文，未知底层 source 仅标明其仍私下保留；安全的 I/O 类别、OS code、
WebSocket protocol variant、Close code/reason、JSON 位置及具体本地 check 可供定位。
同一次失败的两个事件共享 diagnostic ID；正常 local shutdown 只有 clean、nonterminal 结束记录。
提交前拒绝及既有吞错分支只发布 nonterminal 诊断，不伪造连接关闭。本文所述观测补充不改变
provider 既有拒绝、校验、限额、超时或恢复行为。

`with_compaction_observer` 为既有摘要 worker 单独记录请求、响应与错误，避免与前台调用身份混淆。
worker 必须完成配置的审计回执后才能发布 Ready；回执错误使候选以 `Observation` 失败，
保留前台既有上下文。callback panic 仍按 worker panic 的取回规则原样传播。此选项不改变摘要
选源、验证、安装或 reset/shutdown 所有权。

`with_call_observer` 是独立的 Frame-native HTTP accounting 通知接口，不替代上述审计回执、
raw-body request observer 或现有 validated usage callback。每次实际 transport 首次 poll 产生一个
全局唯一 `call_id` 的 `Started`，随后产生一次 `Finished`，区分 completed、cancelled、failed 和
incomplete。准备拒绝和 handoff 前 continuity retry 不生成 HTTP call；重新发送的实际 HTTP attempt
各有独立 ID。reqwest 的透明 retry 和 redirect 均关闭。Main/Temporary 与后台/forced summary 使用
同一通知接口；summary worker 在创建时保留不可变的触发 Frame target、revision 和 basis，不能绑定为
之后的前台调用。已有 background worker 被 forced wait 复用时仍保持最初 kind 和 origin。

accounting snapshot 仅含模型、时间、状态、Frame identity、有界 response/request ID 及受入站字节
上限约束的结构化原始 usage；不包含 prompt、模型正文、URL、认证或任意 headers。仅提取明确的
request-ID headers。供应商扩展 token/cost 字段完整保留在 usage 内，不以四个标准计数替代原始数据；
缺失 usage（包括取消或失败）为未知，不能记作零。此接口不设定价格、币种或业务 Turn/Plan 归属，
也不把 upstream completed 等同于 Application commit。

accounting sink 是有界、非阻塞的诊断通知，明确采用 panic-contained 契约，不能因通知失败而取消、
重试已发送请求或改变业务输出。这是新诊断接口自身的契约，不改变 Engine/usage callback 的原有
panic 传播。正常取消通过 HTTP future/stream/worker 的 RAII guard 发 terminal；其他 panic 的 unwind
不再次进入任何 callback，因此该异常路径不承诺 terminal 通知。

`with_stream_observer` 是另行显式开启的原生 Responses 实时 transport 诊断接口，允许观察私有
request/output 内容。每个事件携带与 accounting 相同的 call ID、不可变 Frame revision、调用 kind、
墙钟时间和同一次尝试的单调 elapsed milliseconds。它在 transport 首次 poll 前交付精确请求 JSON，
收到响应头时交付 HTTP status 和同一 request-ID allowlist，非空网络 chunk 到达时交付字节数，
解码 SSE 后、protocol admission 前交付原始 event/id/data，并在终态或普通取消时交付 outcome。
JSON 摘要与 HTTP 错误响应交付受既有字节上限约束的 response body。SSE 到达不代表对应 fact
已经进入 canonical history；Completed 同样不代表 Application commit。此诊断不能承担业务 authority。

该接口默认关闭，不在关闭时复制 request/output。它不暴露 URL、凭据或任意 headers；完整内容的
存储权限、事件/字节保留上限、截断说明由显式开启它的 host 负责。sink 必须有界、非阻塞，建议
排队做 I/O；采用与 accounting 相同的 panic-contained 契约，通知不改变请求、输出、连续性和清理。
legacy ProviderPort 与其他 JSON adapter 不进入此原生 Responses 契约。

`with_parallel_tool_calls(bool)` 控制 foreground Responses 的多调用请求选项，默认 false，
不绕过 Application 的工具准入。`set_prompt_cache_comparison_response_id` 为后续 foreground
请求设置可选 cache comparison hint，`None` 移除；hint 与多调用选项都进入同一最终 wire body
和预算检查。摘要请求不继承前台 comparison hint。这些选项不改变 canonical history 或 continuation。

## 12. 必须保持的不变量

1. Component state是业务权威；canonical transcript是shared causal truth；Provider private continuation
   不是业务数据库。
2. `RenderedProjection`始终完整；dirty tracking只能用于内部reconcile优化。
3. 一个Application固定一个logical target、一个FrameSession和一个ReactionPort；不公开替换port或mutable
   session API。
4. `declare()`是幂等snapshot read；相同declaration不推进state或invalidate Frame。
5. TargetIdentity和FrameProfile在mount期间稳定；epoch在同一identity内单调且不得复用。
6. Frame prepare不推进history、revision、diff baseline或ToolOutput receipt。
7. submit返回Pending/Err都证明未handoff；crossing poll必须同poll Ready(Ok)。
8. successful submit后的private commit同步、不可失败且无await；post-handoff fault不回滚。
9. Full/Delta由private FrameSession决定；port不能读取complete checkpoint或自行重算semantic diff。
10. matching head只是Delta必要条件；v1 replay view必须append-compatible，non-append view在缺少
    occurrence provenance时fail closed；未来provenance-bearing replacement必须Full。scope变化会把旧scope
    provider occurrences和未reconcile canonical tail转为持久ambiguity fence，value-only跨scope claim
    必须typed fail closed。
11. Component envelope、total canonical Frame和provider wire/token limits分别检查，且都不truncate。
12. 每个visible fact先commit canonical history，再dispatch Component event。
13. normal EOF必须有且只有一个valid ReactionCompleted；EOF本身不等于reaction成功。
14. partial admission必须保证interrupted replay可编码；fault/drop物化已经发布的实际文本和中止事实。
15. required port-private causal artifact不是可丢cache；丢失后只有proven rebuild或fail closed。
16. ToolCall commit后立即启动lane；fact stream和lanes并发推进，不同lanes可以并发但mutation保序。
17. ToolOutput只在下一Frame successful handoff时作为ordered input commit，receipt只消费一次。
18. 下一Frame必须闭合全部pending ToolCall，不能以Fresh、Full或context reset绕过。
19. 每个 Frame exchange handoff 一个 Frame；`next_session_frame()` 可在同一 active reaction 内
    继续新的 exchange。每次都重新 preparation 并完整结算；continuity retry 只能发生在该 Frame handoff 前。
20. Signal dirty、读取latest、Provider EOF和task completion都不自动调用`react()`。
21. `Application::run()`是默认固定循环；direct `react()`是手动单步接口。Component preparation决定何时
    允许提交，exit决定正常结束；兼容的Component demand只表达sticky demand，固定循环不依赖它。
22. Skill latest/subcommand不隐式render或react；late act/plugin message不能越过ingress generation。
23. cancellation不回滚已commit Component state、canonical fact、sealed private artifact或外部副作用。
24. mounted handler/task/demand capability受mount generation fence，旧mount不能影响新mount；unmount先fence，
    再abort并await tasks，之后才能发布replacement projection。
25. pre-handoff和post-handoff 定向 interrupt 不自动开始reaction，也不取消其他流；丢弃 waiter 不触发取消。post-handoff
    保留已commit/admit的state，把open text标记`Interrupted`，并以exactly one预留
    `Tool execution was cancelled; its outcome is unknown.` ToolOutput闭合每个未完成的已接纳ToolCall。下一次
    显式`react()`必须从port的truthful continuity declaration继续。
26. Runtime不吞掉Component/render/handler/tool/parser/observer的原始panic；managed streaming的临时payload
    保留和adapter例外遵循上面的User panic boundary。Tokio task panic是另一种无法自然跨栈
    的user-code例外：必须在当前/下一outer driver boundary用原payload直接stack unwind。sibling abort立即发起，
    但drain不能阻塞unwind。caller自行catch任何user panic后都不能恢复Application的业务执行，并必须丢弃可能已
    mutate的user资源；Runtime不提供poisoned-state recovery。task panic在resume前额外把Application标记terminal，
    仅允许后续API确定fail closed或consuming shutdown，不能重复传播、declare、render或handoff。
27. task supervisor第一次启动actor后固定Tokio runtime identity；foreign/terminated runtime必须在下一次driver
    observation或task operation时确定`Closed`，不能继续handoff或留下永久Pending retirement。
28. production owner的shutdown acknowledgement必须发生在active reaction join、mount fence和全部task destructor
    完成之后；取消shutdown waiter不能取消已经取得唯一Application ownership的cleanup。
29. FrameSession prepare和Provider handoff前，当前operation的全部active preparation必须完成，且其
    Signal写入必须先reconcile。同一execution wave的所有未完成slot并发poll，只有全部`Ok(())`后才reconcile；
    首个被观察到的error会drop该wave其余future。最多16个execution waves，clean且无unfinished hook时early success；只有
    dirty的第16 wave之后才有一个不得dispatch新factory/future的final reconcile。success必须同时clean且无
    unfinished hook；若仍需另一wave，零handoff并以`PreparationGraphUnstable` terminal fail closed。
30. 每次显式`prepare()`、`react()`及会话内下一Frame都创建新preparation operation，并使每个active `(mount generation, lexical slot)`
    运行一次；rerender跳过本operation已完成slot，新mount运行。ordinary failure或pre-handoff cancellation
    不自动重试，并保留同一个Application供下一次显式operation使用；下一次从全部active hooks重新开始。
    同一`react()`的continuity retry不得重新运行preparation。
31. 同步mount可以公开provisional bootstrap projection；`ProjectionSnapshot::is_prepared()`是已发布projection
    的checkpoint而不是readiness cache。dirty可以与prepared同时为true；新的含preparation declaration的
    projection在当前operation完成前为provisional，prepared bit不能跳过未来operation。
32. preparation factory和future在mount fence外执行，dispatch前authorize mount且完成时verify mount；
    retired generation不能record completion或publish late Signal write，retirement前Signal写入仍
    authoritative且nontransactional。Runtime只等待返回future，不保证detached work；它不提供exactly-once，
    factory/future必须tolerate repeated/partial execution和cancellation。direct factory/future panic原样unwind。
    普通preparation error为`Preparation` stage/reason，持续remount graph为terminal
    `PreparationGraphUnstable`，legacy host遇到declaration为`ComponentPreparationsUnsupported`。
33. `ephemeral` 必须显式搭配 `repeat`。每个提交的 Frame 都在 replay、staged inputs 和 ordinary
    projection 之后发送完整当前 ephemeral prompts，保持其 projection traversal 相对顺序；原始
    prompt 不进入 canonical history、provider retained context、continuation baseline 或 compaction。
    它们的消失不发送删除 POM，模型输出和工具事实保持正常保留，legacy execution 明确拒绝。
34. POM 不是 XML；所有渲染正文及属性值不做 XML 或 Markdown 转义，包括显式 Markdown 节点。
    渲染结果不得由代码反向解析。代码消费结构化数据，
    unit test 验证结构、状态与行为，不验证 prompt 渲染。

## 13. 非目标

本文不规定：

- Chess、裁判或其他业务领域规则；
- 某个ToolCall的业务schema和执行实现；
- 多条同时写入主线的 reaction、multi-checkpoint delta 或 durable session recovery；
- 任意 mounted hook/future 的透明 clone、自动业务 snapshot 或分支历史自动 merge；
- public mutable history/session API；
- framework-owned AgentLoop、public Reactor trait或Component-owned scheduling policy；
- task retry/backoff、durable jobs、unbounded coroutine inbox或resource/action最终API；
- global preparation cache、readiness store或resource subsystem；
- Skill subcommand schema、Plugin multiplexing wire syntax或UI/JSONL展示格式；
- 实现顺序、迁移进度和发布里程碑。
