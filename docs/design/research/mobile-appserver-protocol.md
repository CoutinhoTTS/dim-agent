# 手机会话与 App Server v4 的读写转换

本文研究已获准的手机如何读写远端 Dim 会话。转换的两端是手机已有的操作与显示模型，以及 App Server 已公开的业务接口。下文的“手机操作”列表示用户可观察的操作。表中的 v4 方法和字段可以用本仓库的源码核对。所有时序均为虚构示例，供以后实现时验收。

按 Android 和 iOS 生产调用点的协议名去重，两端各可识别 77 种请求、40 种通知，两端重复的名称只算一次。其中会话、聊天、审批和提问合计 13 种请求、23 种通知。交互终端单独占 24 种请求、5 种通知。这个口径包含心跳，排除账号管理、配对和底层传输。后续读写接入的范围取决于下表中实际支持的操作，不能从这组数量推算改动行数。

## 1. 哪些能力能表达

手机现有操作和原生业务接口都使用 JSON-RPC。App Server 的普通业务帧是一行一个 JSON 对象，读端须能处理一帧拆成多次读取、一次读取含多帧。信封里的 `id` 只用来匹配这次调用的回复。需要转换的是操作的含义、结果的形状和状态变化的时机。RCP 提供已认证链路。`terminalTransport` 打开通往远端 App Server 的字节流。后续手机接入可以在这条流上使用 v4。每条新的业务连接先发 `hello` 协商 v4 和 `features`，依赖 Session 插件的方法还要查该会话的 `session.methods`。设备授权、能力发现和一次业务写入的受理各有自己的结果。[原生共享](../remote-sharing.md) · [业务流与 TUI 回连](native-terminal-targets.md) · [App Server 方法与通知](../../../crates/dim-app-server/src/protocol.rs)

| 手机操作 | v4 入口 | 转换及范围 |
| --- | --- | --- |
| 列出可继续的会话、选择目录 | `session.catalog`、`workspace.files.directories` | 会话行保留目标电脑给出的 Session ID、标题和工作目录。工作区聚合可查已宣告的 `session.workspace.summaries`。目录浏览另读所选电脑上的目录。相同筛选条件下将返回的 `nextCursor` 原样用作下一次会话列表查询的 `cursor`。末页不带该字段。换电脑、筛选或目录时重新分页。手机已有的工作区标识不能直接当作远端路径，置顶规则也不能从会话排序推断。 |
| 打开会话、翻旧消息 | `session.attach`、`session.history.display`，或有界的 `session.history` | 一次“打开”分为建立订阅和读取选定分支的历史窗口。翻页只取历史，继续使用同一订阅。见第 2 节。 |
| 发送、恢复发送结果 | `session.submit`、`session.input_lookup` | 手机为操作保存的同一个 UUID 作为 `submissionId`。受理、消费和模型答完是三个时点。见第 3 节。 |
| 引导当前运行、排队稍后执行 | `session.submit` 的 `mode` | 用户选择引导时带 `steer`，明确排队时带 `queue`。受理后等消费事件更新队列。整队重排等操作逐项看所有者接口。 |
| 创建并发送首条消息 | `session.create`，取得会话后再提交 | 需要两份结果。保留创建返回的 Session ID，附加到会话后将首条输入交给目标分支。见第 3 节。 |
| 停止当前工作、离开页面 | `session.stop`、`session.detach` | 用户主动停止时对原目标分支发 stop。返回列表或关闭页面释放订阅。之后仍可回到远端已有会话。按单个子活动取消仅在有等价操作时提供。 |
| 工具审批、回答提问 | `approval.respond`、`session.question.pending`、`session.question.respond` | 审批与提问的标识、参数和终态不同。按第 4 节分别转换。 |
| 分叉 | `session.fork` | 手机仅给会话 ID 时信息不足。v4 的 `at` 指定继承到根分支的哪条序号。能确定这个位置才提供该动作。 |
| 模型、上下文及设置 | 如 `session.model.get`、`session.model.update`、`session.context.usage` | 仅映射已宣告且允许当前调用者使用的设置。保留服务端的值域、作用范围和拒绝结果。读不到的用量留空，不能显示为零。 |
| 附件 | `native.uploadSessionFile` | 已有会话的文件可走独立业务连接，写请求头，等 `native.uploadSessionFile.ready`，写满声明的字节数，再等最终回执。手机的分块进度只能说明已发送多少。提交消息引用的是成功上传的文件。新会话先取得 Session ID。最终回执丢失时，文件可能已保存，手机仍缺少已确认的引用。[上传与回执](../../../crates/dim-client/src/upload.rs) |
| 交互终端、代码审阅、文件版本操作 | 按 App Server 的实际能力留空 | PTY/tmux 的输入、屏幕同步、控制权和恢复，与传送 App Server 字节流是不同操作。已有 worktree 创建或文件搜索，也不能据此推导出 PR/MR 评论、合并或文件回滚接口。界面仅展示可完成的动作。 |

保留手机业务协议时，提供方需要把事件组装为手机期待的消息页，保存翻页位置，并逐项满足原操作的回执语义。直接接入 v4 时，Android 和 iOS 可保留聊天界面，将这两项转换放在各自读取历史和提交输入的位置。这样手机就能分别显示“输入已受理”和“运行已开始”，也能直接保存分支游标。要求发送时立即返回运行标识的手机调用方须调整成功条件，或等到能可靠关联的运行事件。只改字段名无法满足这个条件。[会话目录](../appserver/session-catalog.md) · [公开服务接口](../service-faces.md)

## 2. 读取一段对话

### 确定分支和读取边界

手机现有的“打开会话”把首屏消息和后续订阅合成一步，调用方预期先得到完整消息页，再按顺序追加实时变化。v4 允许在历史读取完成前收到通知。要维持相同的首屏体验，读取顺序如下。

1. 打开会话前准备接收并暂存该连接的通知。向选定电脑发 `session.attach {sessionId}`。支持 `session.history.display` 和 `session.history.detail` 时可附 `display: true`。按目标连接和 Session 分发通知。
2. “继续当前对话”取附加回复的 `defaultBranch.branchId` 与 `defaultBranch.sequence`。后者是这条分支的已发布位置，作为首屏历史的 `through`。回复顶层的 `sequence` 属于根分支。若选的是另一条分支，读取该分支自己的 head。默认分支、旧页面和其他电脑的游标不能互用。
3. 读所选分支的有界历史。显示页支持 `tail` 时读取最近窗口，支持 `transcript` 时与 `tail: true` 一起用。否则按已宣告能力读取相应的有界历史页。首次读取和向前翻页分别使用对应模式的参数。固定同一 `through`，以前页返回的 `nextBefore` 作为排他 `before`。显示尾页的 `done` 表示已到该方向尽头。原始 `latestTurn` 的 `done` 只表示读完最近一轮。若还有更早位置，用户可用 `before` 继续读出这一轮之前的历史。经过过滤的空页或短页也可能还有下一页。
4. 将页内已提交的事件按服务端顺序转成消息和工具状态，再消费暂存通知。用电脑、会话、分支限定事件身份，对已经处理的同一事件只应用一次。聊天窗口只覆盖该页选取的内容。待审批、模型配置、分支状态和生成中的预览走各自的通知或状态读取，不能按聊天页的 `through` 一并丢弃。
5. 翻旧页只向前补历史，实时区继续前进。切会话、换分支或重连后，旧连接或旧页面迟到的回复只能更新它原来的读取。重连重新附加，从新的已发布位置恢复，并重新核对待处理事项。

手机的 `beforeMessageId` 指向消息页，v4 的 `nextBefore` 指向原始序列中的边界。一条消息可能由多条事件组成，边界处还可能只有被过滤的事件。直连时保存本页的分支、`through` 和 `nextBefore`。若对外保留手机协议，则由返回消息页的一方保存这份对应关系。不能从最早一条可见消息的标识推算序号。

[显示读取与游标](../appserver/session-display-read.md) · [历史窗口](../appserver/session-history-window.md) · [原生客户端怎样选择恢复位置](../../../crates/dim-client/src/wire.rs)

### 将实时输出合并到历史

`session.event` 携带已提交的产品事件。文本、思考及工具调用根据事件中的请求、内容块或调用身份归到原消息，保留事件 ID 和分支序号用于回放。输入在 `input/message` 建立用户消息行，`input/consumed` 更新该行的消费状态。工具结果按发起调用的事件和调用标识归到原工具项，后续运行复用相同调用标识时不会覆盖旧结果。`session.display` 可传已提交事件的显示摘要，用它更新相应位置。

`session.model.progress` 是可替换的生成预览，没有持久序号。在同一分支、模型请求和内容块内保留已提交正文和当次预览。`textOffset` 按 Unicode 标量计数，表示本次模型请求在预览前已提交的正文总长度。块标识用来定位显示行，offset 仍按请求累计。思考内容使用独立的 `thinkingOffset`。按请求累计的已知前缀与 offset 对齐时，用最新预览替换未提交尾部。正式 `step/text` 到达后按已提交范围更新前缀并消除重叠。若正式正文已越过 offset，只保留预览中尚未提交的后缀。比如已提交「甲🙂」，offset 为 1 的预览是「🙂乙」，此时显示「甲🙂乙」。offset 超出已知前缀时先等正式文本或补读。不能按 UTF-8 字节、UTF-16 下标切正文。手机如果只能追加内容，可以只发已提交增量。重连从正式历史重建，旧连接的临时预览不落入聊天记录。[通知结构](../../../crates/dim-app-server/src/tree_protocol.rs) · [已有客户端的增量转换](../acp-gateway-implementation.md)

下表里的分支位置和正文都为示例。

| 到达顺序 | 手机结果 |
| --- | --- |
| 附加给出选定分支的上界 40。读历史期间收到已提交事件 41。首屏随后返回 | 绘制截至 40 的历史，再应用 41。稍后按原上界翻页时，41 仍只显示一次。 |
| 同一模型正文块先预览「明天去」，新预览改成「明天见」。正式文本为「明天见」 | 先替换预览，最后只留下正式的「明天见」。切后台再回来，历史中能读到同一条正式文本。 |
| 查看分支 A 时请求了旧页。用户切到 B 后 A 的回复才到达 | B 的列表和游标均沿用 B 自己的状态。A 的页不能合并到 B，即使两条分支的序号相同。 |

## 3. 写入和回执

手机现有的纯文本发送可将 `message` 交给 v4 的 `text`，将该次草稿的 UUID（`clientMessageId`）原样作为 `submissionId`。结构化内容走 `user.content`，同一请求的 `text` 和 `user` 互斥。手机原有成功回复可含运行标识，v4 的输入回执没有这个字段。运行开始和结束由后续事件确认，不能拿输入 ID 填运行 ID。

一条输入有三种相关标识。JSON-RPC 请求 ID 关联本连接上的回复。`submissionId` 是发送方为一次用户意图生成并保留的 UUID。已提交输入拥有服务端返回的事件身份。手机先保存挂起操作的目标电脑、Session、分支、`submissionId` 和原始输入，再发 `session.submit`。同一操作跨断线仍使用原标识。用户编辑正文后重新发送属于新操作。默认分支已经改变时，也要回到原分支查询原操作。

| 收到的证据 | 对应的手机状态与后续读写 |
| --- | --- |
| submit 返回已提交的 `event`，可附 `warnings` | 将本地发送项关联到该输入，显示已受理。实时通知若先于 RPC 回复到达，随后用同一输入身份合并。模型运行状态继续按分支事件更新。 |
| 参数或准入拒绝，且 submit 契约保证此请求未提交 | 保留草稿，展示对应错误，允许用户修正。这个保证只适用于有明确承诺的提交错误。 |
| 连接中断、响应丢失、`submission_unknown` 或契约未保证拒绝的其他错误 | 保留待确认。重新附加后用原 `sessionId`、`branchId`、`submissionId` 调用 `session.input_lookup`。 |
| lookup 给出 `status: accepted` 和 `event` | 关联原发送项，结束等待。 |
| lookup 给出 `status: unknown` | 尚无可见回执，原请求仍可能在途。保留待确认，稍后再查。允许重试原内容时仍用原标识。另发新标识可能产生第二条输入。查询失败也保留待确认，并展示查询错误。 |

**丢回执示例。** 手机发送一次，电脑已提交输入，网络在 RPC 回复前断开。重连时 lookup 找到该事件，历史也含同一事件。最终只有一条用户消息。若 lookup 先返回 unknown、稍后才返回 accepted，中间保留原发送项和原标识。[提交与查询的线协议](../../../crates/dim-app-server/src/protocol.rs) · [原生提交与错误约定](../../../crates/dim-app-server/README.md#session-submission-errors) · [已有客户端对不确定提交的处理](../acp-gateway-implementation.md)

**创建并发送首条消息。** 普通交互式 `session.create` 和 `session.submit` 是两个操作。收到创建回复后先保存 Session ID，再附加、选定分支、发送首条输入。发送途中断线，用已知 Session 查询输入。若丢失的是**创建**回复，手机还没有可供 lookup 的 Session ID。显示创建结果待确认，保留草稿，让用户从目录确认会话。不按标题或时间自动猜，也不自动再建一个会话。这个组合尚不能承诺“一个命令重试后必定恰好创建一个会话并发送一次”。

## 4. 审批与提问

工具审批从 `approval.request` 取得 Session、分支和请求 ID。回复 `approval.respond` 时原样带回，决定取用户选择的 `allow` 或 `deny`。用户按下按钮后保留正在提交的状态。收到该请求的首个终态通知（`approval.resolved` 或 `approval.cancelled`）就撤下对应提示。竞态下另一端可能已经处理或取消。批准不等于工具已启动。重连按 App Server 在附加时重放的待审批请求恢复，聊天历史里的旧提示不能变回活动按钮。[审批通知](../../../crates/dim-app-server/src/tree_protocol.rs) · [附加后重放测试](../../../crates/dim-app-server/tests/transport_flow/approval.rs)

回答提问依赖 Session 宣告的 `session.question.pending`、`session.question.respond`。按服务端给的分支、`requestId`、`callId` 和题目 ID 对应用户答案，保留选项和自填文本。显式谢绝才发送 `declined: true`。关掉页面只退出本机编辑。遇到 `question_not_pending` 时查看该批次的 `step/tool-result`。已有结果就关闭提示。尚无结果则保留草稿，允许再试。多端同时答题时，以工具结果收敛。[提问契约](../plugins/Questions.md) · [原生客户端的提问应答](../../../crates/dim-client/src/question.rs)

## 5. 后续接入的验收边界

协议研究可通过上面的操作语义和时序核对。后续客户端接入时，可把同一组虚构输入分别应用到 Android、iOS，并用直连同一 App Server 的结果作对照。

- 一页历史与实时事件交叠、预览被替换、包含 emoji 的输出跨越已提交边界、分支切换后收到旧回复，各自只更新对应的消息。
- 已受理但回复丢失、明确拒绝、查询暂时 unknown、创建回复丢失，分别得到第 3 节的四种可见结果。
- 另一台设备先回答审批或提问时，两个手机页面最终都撤下已失效的操作。服务端缺少相应能力时，客户端不提供入口。已支持的读取遇到错误时则保留错误和重试状态。
