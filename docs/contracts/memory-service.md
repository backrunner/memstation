# 独立记忆服务接入契约 1.0

本文描述当前实现的 MemStation 数据面和管理面。完整 Run 调度、context handle 和网关自动补群历史仍属于后续架构扩展，不是本契约的可调用接口。Mimic 保留自己的 AI Runtime、短期窗口、参与判断、发送状态和上下文预算，独立摄取与检索不会再次代理经过 MemStation Gateway。

部署、broker、自动化检查入口和恢复步骤见 [接入说明](independent-memory-integration.md)。

## 认证与范围

数据面使用 MemStation Agent API Key：`Authorization: Bearer <memory service credential>`。它与 MemStation 调用外部 AI broker 的凭据不同，两者均不是模型厂商密钥。数据面不接受 admin token。

| 字段 | 实际语义 |
| --- | --- |
| `X-MemStation-Workspace` | 已授权 Workspace ID；省略时使用凭据或 Agent 默认值。不能通过 body 指定 owner |
| `X-MemStation-Audience` | 可选 JSON：`{"kind":"workspace"}` 或 `{"kind":"direct","actor_ids":["actor-id"]}`。由宿主核心填写，不交给 LLM |
| `Idempotency-Key` | events batch、创建窗口、forget、retract、export 的稳定请求标识 |
| `partition_id` | 已绑定空间内的分区选择；空串为 Workspace 受众。私有分区同时要求被授权 Agent 和完整输出受众均匹配 |
| `expected_revision` | finalize、候选审核、发布撤回和管理修正的 CAS；不是任意覆盖开关 |

HTTP Header 同名多值和非法受众 JSON 均拒绝。gRPC 使用小写同名 metadata；授权先于读取，消息中的昵称、role、metadata 和任意 workspace/actor 文本不授予权限。候选在 top-k 之前按空间、分区和查询条件过滤；精排后重读来源/记录与当前授权。Admin 私有读取需要显式 partition，记录审计。

成员 Actor 与 Agent 权限分别建模。外部身份由管理员绑定的 Integration 命名空间映射，显示名不参与授权。客户端不能凭相同人名跨空间查询。`GET /api/v1/capabilities` 只列出当前范围。

只授予 `memory.read` 时，Agent 可以检索派生记录和来源版本标识。要读取原文片段或引用正文，还须授予 `sources.read`。显式请求片段而缺少原文权限时返回 403，单独查询不可见的记录返回 404。网关注入、工具检索和详情使用相同边界。已批准的派生记录本身仍可能包含原文中的信息，需按内容敏感性授予读取权限。

## 数据面接口

| HTTP | 权限 | 返回与语义 |
| --- | --- | --- |
| `GET /api/v1/capabilities` | 有效业务凭据 | 版本、有效能力、当前 access、runtime、限制；`ready` 或 `memory-disabled` |
| `POST /api/v1/events/batch` | `events.write` + Integration grant | 202 receipt；源事件、消息投影和 outbox 同事务，不调用文本模型 |
| `POST /api/v1/conversations` | `events.write` | 201 窗口；body 为 workspace/integration/external_space/thread/partition |
| `GET /api/v1/conversations/{id}` | `events.write` | 窗口 ID、stream、revision 和状态 |
| `POST /api/v1/conversations/{id}/finalize` | `events.write` | `{"expected_revision":n}`；202，重复版本封存幂等 |
| `GET /api/v1/ingestions/{id}` | `events.write` + 当前集成授权 | 返回同用户、工作区和分区下的连续水位、generation、阶段与失败状态 |
| `POST /api/v1/memory/search` | `memory.read` | query、subject_actor_ids、date_from/date_to、top_n 等已有过滤；返回 records 和 trace |
| `GET /api/v1/memory/records/{node_id}` | `memory.read` | 节点对应业务记录及 generation/revision；隐藏的 ID 返回 404 |
| `GET /api/v1/sources/{message_id}` | `sources.read` | 当前有效 revision 的正文、主体和引用；失效正文不可读取 |
| `POST /api/v1/memory/candidates` | `candidates.write` | 工具候选，不直接写事实；明确 kind/content/subject_actor_ids/source_refs |
| `GET /api/v1/memory/candidates[/{id}]` | `candidates.write` | 候选及处理结果；列表 `after` 为上一页最后 ID，最多 100 条 |
| `POST /api/v1/sources/retract` | `sources.retract` | `{"source_refs":[...]}`，返回可追踪删除 operation |
| `POST /api/v1/memory/forget` | `memory.forget` | source_refs/node_ids/actor_id/workspace + partition_id；先阻断读取，再异步清理 |
| `POST /api/v1/exports` | `memory.export` | 当前选定分区导出 operation；结果保留 24 小时，下载再次复核来源 |
| `GET /api/v1/operations/{id}` | 对应删除/撤回/导出权限 | read_blocked、online_cleaned、journal_persisted、backup_status、失败、到期时间及结果 |
| `GET /api/v1/usage` | `usage.read` | 按已授权的工作区和分区读取 direct / broker / 本地抽取调用。支持阶段、策略、模型、状态及时间筛选。`after` 为上一页最后 ID，最多 100 条 |
| `GET /api/v1/usage/summary` | `usage.read` | 按服务开始调用的时间聚合整个区间的次数、时长、输入、输出与缓存明细。费用以调用记录的上游回报为准，缺失价格不视为零。见 [处理与用量](../architecture/memory-processing.md) |
| `POST /api/v1/usage/{id}/reconcile` | `usage.read` | 对账本工作区和当前分区内的 broker unknown 调用。结果未知不宣称零费用 |

`workspace:true` 的 forget 指整个选定 partition，不隐式擦除不可见私有分区。删除所有分区需要逐分区显式管理操作。导出权限不自动包含原文读取：缺少 `sources.read` 时剔除原文 segment、证据正文和源 metadata，保留派生内容与 sourceRefs。普通 recall/inspect 同样遵守这个边界。

能力键包括 `server_isolation`、`multi_workspace`、`private_audience`、`memory_search`、`independent_ingestion`、`actor_attribution`、`external_actor_mentions`、`batch_idempotency`、`source_retraction`、`forget`、`source_read`、`processing_watermarks`、`candidates`、`candidate_review`、`memory_inspect`、`recall_explanation`、`usage`、`broker`、`export`、`publishing`。隔离粒度为服务端 owner + Workspace + partition；发布和批准只对有管理权限的入口声明。存储或删除恢复不可用时全部关闭。直连模式不虚报 broker 用量能力。

## 事件、来源与窗口

管理员先配置 Integration、外部空间绑定、观察 Agent 和允许的事件类型。每批事件显式指定已授权的工作区、集成和外部空间，同一批次共用来源流。当前外部观察入口只接受工作区受众，非空 `partition_id` 会被拒绝。获取窗口、封存窗口和读取回执都复核集成授权。同工作区的其他 Agent 不能仅凭窗口或回执 ID 读取处理状态。

```json
{
  "workspace_id": "ws-group-a",
  "integration_id": "integration-chat",
  "external_space_id": "platform-room-a",
  "thread_id": "topic-1",
  "events": [{
    "event_id": "event-9001",
    "type": "message.created",
    "source_message_id": "platform-message-501",
    "source_revision": 1,
    "speaker": {"kind":"human","external_id":"member-42","display_name":"小林"},
    "occurred_at": "2026-10-25T10:00:00Z",
    "parts": [{"type":"text","text":"我最近开始学习摄影"}]
  }]
}
```

`parts.type` 支持 `text`、`quote`、`mention` 和 `media`。引用和提及保留类型标记，提供的引用文字属于本条观察的输入。结构校验并不构成被引用人身份或引文真实性的证明。`reply_to` 和引用来源使用 SourceRef。带媒体的观察还要通过相应的类型和工作区检查。原文回放只在显式声明的文字或图片描述范围内计分。

`/memory/records/{id}` 的 Node ID 是不透明字符串，客户端按单个路径段 URL 编码；服务端恰好解码一次，不以冒号、百分号或其他字符推断 ID 结构。访问仍按 Workspace/partition 授权。

SourceRef 是 `workspace_id/message_id/revision/part_index/span`。span 为单个内容块内 Unicode code point 的 `[start,end)`，不是 UTF-8 字节或 JavaScript UTF-16 索引。模型抽取使用有效原文片段，并验证 subject_actor_ids；原话、引用和 model_inference/human_attestation 通过 support_kind 区分。

以集成和来源消息 ID 识别外部消息。使用稳定的 `Idempotency-Key` 重发同一批次可取回原回执。同键不同内容返回 409，整批拒绝。每批 1 至 100 个事件，每个事件至多 64 个内容块。单块文字最多 64 KiB，批次文字及媒体描述总计最多 1 MiB，HTTP 请求体最多 2 MiB。来源版本单调递增，先收到删除也会留下墓碑。

`message.edited` 提供新的完整投影和 event_id。`message.deleted` 不带正文，事务直接失效源与派生记录；不依赖语义模型可用性。bot speaker 必须携带 `delivery_status:"confirmed"` 和 `delivery_receipt`；草稿、unknown 发送和内部计划不能作为 utterance。工具/人工观察通过 candidate 提议，不伪造群消息。

同一事件换批次键重投时，重复项沿用首次分配的消息 ID 和序号，不推进水位。同一消息的同一版本不能使用不同事件 ID 重写。已删除消息不再接受正文覆盖。文档写入会复核显式来源的空间、分区、版本和内容块，来源失效后拒绝旧任务重新写入。索引水位不得超过已接收水位。

窗口空闲 5 分钟、达到 100 条消息或触发 `MEMSTATION_INGESTION_WINDOW_BUDGET` 时封存。预算按序列化后的 UTF-8 字节计算。也可以先获取窗口的当前版本，再用 `expected_revision` 显式封存。封存和 outbox 写入在同一事务中完成。编辑或撤回会隔离旧窗口，将仍有效的消息交给修复窗口。

```json
{
  "id":"receipt-id","workspace_id":"ws-group-a","stream_id":"stream-id",
  "generation_id":"generation-id","accepted_sequence":12,"indexed_sequence":8,
  "status":"processing","stage":"analysis.extract","retry_count":0,"dead_letter":false,
  "events":[{"event_id":"event-9001","status":"accepted","message_id":"internal-source-id","sequence":12,"conversation_id":"window-id"}]
}
```

HTTP 202 表示事件已接收。按同一 `stream_id`、分区和 `generation_id` 检查 `status=complete`、`stage=indexed` 及 `indexed_sequence >= accepted_sequence`，再发起依赖这些记忆的检索。水位按连续前缀推进。后续窗口先完成时，早期失败仍会阻塞进度。检查 `retry_count`、`next_retry_at`、`failure_code` 和 `dead_letter` 定位失败。原文权限允许即时查询有效消息。

切换到重建的索引前，服务复核所有仍有效的已封存观察窗口及其向量版本。切换后重新读取回执，使用新的代号。片段只绑定实际覆盖的消息范围。节点 ID、窗口 ID 和来源消息 ID 各有独立语义，不能从一类 ID 拼接另一类 ID。

## 记忆、检索与生命周期

统一记录返回 `workspace_id/subject_actor_ids/kind/content/source_refs/visibility/valid_from/valid_to/revision/status`，保留原有 `type`、`node_id`、`generation_id`。kind 优先使用明确的候选业务类型，旧记录保留原有业务 type；不重新推断历史人的归属。visibility 为 workspace/private，具体受众政策通过管理接口读取。现有 summary/fact/impression/key_memory 和扩展条目继续使用同一 MemoryNode、版本替代链与向量引擎。

检索支持 query_id、明确 query、subject_actor_ids 和时间过滤。trace 包含 query_id/provider_request_id/provider_calls/latency_ms/returned_count/eligible_count/watermarks/watermarks_partial/degraded/failure_code/score_definition。provider 分数保留其原始语义；相似度和精排分数不是事实可信度。injected_count、usedRefs 和回答效果由 Mimic 记录。失败允许宿主使用自己的短窗；不能扩大 scope 搜索。

candidate 的 kind 为 fact/preference/event/relationship/group_habit/summary/inference。待确认 inference 需要管理员给 confirmed_kind 才能批准进入正式记录。批准/拒绝使用 expected_revision；修正候选同时携带 target_node_id/target_revision。相互冲突的 CAS 不覆盖用户草稿。

候选必须处于 `pending` 且版本与审核请求一致。批准会在同一事务内写入文档、索引和审核结果。对已决定的候选再次审核会返回冲突。单次导出限定当前空间和分区，超过 1,000 条文档或 500 条 Key Memory 时明确失败。涉及来源、Actor 或工作区的异步清理在 Worker 完成前保留 `pending`，投递失败记作 `failed`。

发布由管理员明确批准目标副本。目标不继承源原文/Actor 档案/图访问权；没有显式 actor_mapping 时主体为目标 Workspace。来源变化暂停副本，使用 replaces_publication_id 和 expected_publication_revision 重新批准。发布副本不能再次发布；撤回副本也有独立删除 operation 和恢复清单。

forget/retract 首先阻断源、派生节点、发布副本和相关导出；后台清理向量、关系、别名、快照、附件和缓存。多来源记录先整体隔离，剩余来源重新抽取后才恢复。Actor 删除清除该范围贡献及不用的展示名/外部身份，保留其他空间或分区仍使用的身份。迟到 worker、索引重建和恢复都检查权威失效状态。

## 管理与 transport

`GET /api/admin/config` 的只读字段 `semantic_episodes_enabled` 表示当前服务加载的语义事件策略。外部评测会将该字段与声明的策略核对。

HTTP 管理根为 `/api/admin/workspaces/{workspace}/lifecycle`：records/sources/ingestions/candidates/review、publications/retract、forget、exports、operations、usage/reconcile、overview、jobs/{id}/replay、capabilities、generations/rebuild/activate/discard。Integration、partition 和 Agent/grant 在 `/api/admin/workspaces/{workspace}` 下。全部复用业务 service，管理登录采用服务端 session。

管理 overview 使用独立集合位置编码的 `after`，返回 `next_cursor`，不会用某一列表的 ID 跳过另一列表。候选、发布和用量使用 `after=最后ID`。配置目录返回本空间的 Integration/partition 绑定，不列出他人空间。Manager 包含分区选择、接入配置、Actor/来源、水位/失败重放、候选/CAS、发布预览/撤回、删除/导出与 broker/generation。

gRPC 使用增量 `MemoryDataService` 与 `WorkspaceAdminService`；已有 `MemoryService.Search` 复用检索链。消息、receipt、revision、水位均用正式 protobuf 字段；SearchResponse 的 `recall_trace` 保留精确 int64，旧 `trace` Struct 仅作兼容展示，客户端不要从浮点 Struct 读取水位。管理 schema 为 `apps/server/schemas/graphql/memory_admin.graphqls`，Query/Mutation 复用相同服务；GraphQL Long 承载 revision/sequence。

| HTTP | gRPC | 稳定含义 |
| --- | --- | --- |
| 400 | InvalidArgument | 无效事件/字段/候选 |
| 401 | Unauthenticated | 无效业务凭据 |
| 403 | PermissionDenied | 无权限或不可用受众 |
| 404 | NotFound | 不存在或当前不可见 |
| 409 | AlreadyExists | idempotency_conflict |
| 409 | Aborted | revision_conflict |
| 429 | ResourceExhausted | 限流 |
| 503 | Unavailable | memory_unavailable / memory_recovery_pending |

GraphQL 使用对应 `extensions.code`，不以空列表掩盖权限或处理错误。旧 Personal Gateway 协议继续兼容；旧数据只归原 Personal 空间，不猜测群、Actor 或私有受众。新的来源读取与独立摄取必须显式授权。
