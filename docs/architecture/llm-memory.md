# LLM 记忆生成

生成式语义记忆通过配置的 LLM 生成。当前还支持轻量实体提及和混合调度，原文片段使用显式中性评分；策略、来源边界与用量面板见 [记忆处理与用量](memory-processing.md)。已删除的关键词匹配、固定画像、模板事实和隐式故障兜底不会恢复。在线生成式 Worker、generation rebuild 和 Playground 预览复用同一语义处理服务。

## 模型职责与配置

| 阶段 | 配置角色 | 输出 |
| --- | --- | --- |
| 摘要 | `SUMMARY_MODEL` / 用户有效 `summary_model` | 摘要、主题、关键词、重要性、衰减系数 |
| 分析 | `ANALYSIS_MODEL` / 用户有效 `analysis_model` | Fact、可选 Impression、Task/Event/Procedure/Entity/Agent Action/Artifact、语义关系 |
| Key Memory | `analysis_model` | 根据已验证事实和现有 Key Memory 合并长期核心信息 |
| 原始来源片段评分 | 显式中性策略 | importance=1、decay_factor=1；不调用 LLM |
| 人工 Key 的评分 | `analysis_model` | 重要性、衰减系数、活动时间及理由 |
| 向量 | 部署级 `EMBEDDING_MODEL` | Embedding，不参与语义事实生成 |

模型名保持配置化。支持 provider 前缀；没有前缀时使用内部默认 provider。不存在隐式切换模型或规则兜底。

自动 Key Memory 白名单使用 `MEMSTATION_KEY_MEMORY_AUTO_KEYS`，默认 `identity,preferences,projects`。它与受用户开关保护的工具写入白名单 `MEMSTATION_KEY_MEMORY_WRITE_KEYS` 分开；不会再自动把会话 ID 写成 `recent_conversation`。空的自动白名单关闭自动合并，人工管理和工具写入仍按各自权限执行。

## 处理与校验

1. 会话结束、outbox 投递和幂等任务链路保持原有结构。
2. LLM 读取带角色和来源 ID 的原始消息、结构化内容与已完成的提取产物，生成摘要；长文本经过 UTF-8 安全分块和分层 LLM 合并。
3. LLM 分析带会话 `session_time` 与逐消息 `occurred_at`（置于静态 `summary` 与 `existing_facts` 前缀之后以保持 KV-cache 命中）的原始来源，区分否定、纠正、假设、计划、已完成事件和说话人归属；相对时间（如昨天、十天前）按来源发生时间解析为 RFC3339 `valid_from`，同时单独保存原始会话记录日期 `source_session_time`（永不用处理墙钟时间覆盖），显式标注 `subject` 与 `subject_scope`（`personal` / `shared` / `group` / `third_party`），并将未实现的计划、候补、报价或待定诉求提取为带状态（`planned` / `pending` / `cancelled`）及可选时间区间的 `Event` / `Task` 条目而非已完成事实。每条 Fact 保持严格原子化（单命题、不捆绑无关属性），使用受控主类目 `category`（`identity` / `preference` / `relationship` / `work` / `health` / `schedule` / `location` / `travel` / `skill` / `finance` / `opinion` / `event` / `general`）并可选附带多标签 `topics`；所有 Fact 留在统一关系与向量存储中，不按 topic 物理分库，避免硬路由漏召回。
4. 服务端严格校验 JSON schema、受控类目、有限分数范围、数量、长度、原文引用和作用域。每条派生记忆必须附真实来源的精确引用；助手建议不能作为用户事实证据。精确引用存在不代表模型释义必然正确，人工修正仍然必要。
5. 事实替代必须明确引用同属主、相同语义键和 subject 的旧事实。没有明确替代指令时不按相似文本猜测覆盖。
6. 检索索引由统一的 `memory_search_docs` + `memory_search_postings` 倒排 Okapi BM25、高维 `halfvec` HNSW（启用 `hnsw.iterative_scan` 与动态 `ef_search`）、实体倒排和有界图扩展组成；Fact 在 Embedding、BM25 与 Cross-Encoder 重排视图中自动附带 `category` / `topics` / `subject` / `fact_key` / 有效期结构化头，并通过 RRF 多路融合进入宽池级联重排。`categories` / `topics` 仅作为调用方显式传入的软过滤条件，开放检索不裁切跨主题事实。
7. Key Memory 仅引用本次已经验证的 Fact，从允许键中选择更新；没有值得记忆的信息可以返回空结果，不强行构造画像。

PostgreSQL 检索要求节点向量处于 `ready` 状态，且 `embedding_revision` 与节点当前 `revision` 一致。读取事务在实际查询连接上设置迭代扫描。若过滤后不足 K 条，在同一条 SQL 里对相同权限、版本和维度的候选按距离精确排序。授权范围内只有少量记录时，结果可以少于 K 条。近似索引已返回 K 条时仍需单独测量最近邻召回率。

保留的确定性处理负责权限、来源序列化、分块、稳定 ID、引用验证、图结构完整性、时间衰减计算、排序和 Token 装包。这些处理不承担语义事实生成。更大的 `decay_factor` 表示遗忘更慢。

## 失败与重试

- 未配置模型、超时、上游错误、非法 JSON、虚构来源、越权键和不合法分数都会返回错误，异步任务进入既有重试机制；已保存的原始对话不会被规则结果替代。
- 分析允许 `facts: []`、`items: []`、`impression: null`，不会写入空壳记忆或为空 ID 创建向量任务。
- 摘要／分析服务遇到严格 JSON schema 错误时，最多再调用一次配置的 LLM，从相同原始来源重新生成完整对象；不把拒绝的候选当作新证据，不把模型控制的错误字段名提升为指令。每次调用仍受原有预算限制，超时和传输错误不在这一层重试。第二次仍不合法则交回任务重试；引用、分数及事实替代校验不放宽，也不做字符串到数组的语义补救。解析先写入全新的临时对象，成功后才替换结果，避免部分结果或旧 map 残留。
- 摘要和分析在派生写入前持久化已验证结果；同一来源的并发处理保留首个持久化结果，后续任务读取同一版本，存储重试复用结果，避免重复调用产生不同事实。检查点是存储内部字段，不通过记忆 JSON 暴露。
- Key Memory 跳过已被替代的事实，并按允许键读取现有上下文；在摘要上保存候选与原始写入版本，重复任务复用候选；条件写入拒绝覆盖期间的人工或其他任务修改。冲突会保留当前内容并报告任务失败，需要检查后再处理，不能静默覆盖。
- 已经人工改写的文档通过节点版本阻止 LLM 原代次重放覆盖；冲突会失败并保留当前正文和向量。需要重新生成时使用隔离 generation 检查并显式激活。
- 原始片段仍是可检索来源，模型失败不表示已有的来源或已验证摘要必须被回滚。

## Long context

摘要和分析按消息顺序组批，目标分别为 16 KiB 和 32 KiB，按每条正文的 UTF-8 字节数加 64 估算。单条完整消息可以超过组批目标。每次传给模型的 **输入 JSON** 硬上限为 128 KiB，计入转义、字段、数组分隔符、来源 ID 和固定前缀。摘要会为批次编号预留空间。系统指令和模型输出另计，生成预算见[输出与超时](#output-budgets-and-worker-deadlines)。

- 同一会话时间出现多次时，摘要请求统一用 `session_time` 表示，显式保留不同的发生时间。分析仍收到每条消息的时间。
- 单条消息超过剩余容量时，优先在靠近末尾的空白处分开，否则沿 UTF-8 字符边界分开。分片不裁剪，各自独占一批，保留原始角色、序号和来源。抽取引用必须能在本片内核验，再换算为原消息有效正文中的字节区间。助手和系统消息仍只提供上下文。跨片陈述不拼成一条引文。
- 分块摘要按顺序合并，每组按实际 JSON 大小装入连续的摘要，单独一份直接进入下一轮。每次合并至少减少一份，无法继续或模型校验最终失败时整个任务报错。若有 N 个原始块，正常生成 N 份分块摘要，另需至多 N−1 次合并，不含纠错和任务重试。`chunk_count` 只统计原始块。摘要正文、主题和关键词的上限分别为 8,192 字节、120 字节和 24 项。
- 分析在各批复用摘要和排序后的活动事实。固定前缀本身超限，或前缀挤占空间、剩余容量不足一批的目标且必须额外拆分时，服务在发出请求前报错。不会裁掉旧事实、历史消息或尾部。替代引用只能指向已提供的活动事实，关系键在所属批次内解析。跨片语义完整性仍需单独评估。

## 历史数据与兼容

升级前执行版本化迁移 `202610240005_llm_summary_metadata.sql` 、`202610240006_llm_impression_metadata.sql` 、`202610240007_llm_fact_metadata.sql` 和 `202610250001_llm_fact_history_metadata.sql`，为 Summary、Impression 和 Fact 增加 JSONB 元数据，持久化检查点、LLM 来源和原文引用。历史快照触发器同时展开来源元数据，并修正已有嵌套快照，不改变历史内容或时间。检查点通过专用 store 方法合并写入，不重置向量 ready 状态或人工编辑版本。既有规则生成的历史记忆保留；升级不会自动删数据、批量调用模型或替换当前 generation。需要更新旧记忆时，使用现有 generation rebuild，在隔离代次检查后显式激活。新的在线提取和重建均使用 LLM。

Workspace、Actor、Agent 与受众权限遵循 [独立记忆服务契约](../contracts/memory-service.md)；抽取结果不能扩大发言者或调用者的授权范围。

## 实验性语义事件与推理设置

应用迁移 `202610250015_semantic_episodes.sql` 后，可通过
`MEMSTATION_SEMANTIC_EPISODES_ENABLED=true` 启用后续 episode 抽取，默认关闭。
server 和所有 worker 应保持一致配置。关闭开关不删除已保存的 episode，
历史记忆不会自动重新抽取；检索仍可读取已经持久化的类型。

事件叙述与 Fact、summary、task 共存。状态、人物、时间原话和逐字引用由
LLM 提供并受来源校验；来源会话日期单独保存，不用处理时间代替事件时间。
Manager 的记忆类型筛选和详情支持 Semantic episodes。

`MEMSTATION_MEMORY_REASONING_EFFORT` 可显式设置内部摘要、分析和评分的推理强度，
默认空值沿用 provider 默认。当前仅适用于支持该参数的 OpenAI-compatible
Chat / Responses；不改变被代理的用户请求。先核对模型支持值，再在专用环境测试。

启用 episode 时，分析每批最多 12 段来源、6,000 字节，最多 32 批；
完整验证的批次按输入、策略和推理设置持久化，后批失败重试可复用先前结果。
批次 checkpoint 总预算为 256 KiB，不对外返回内部元数据。

原始文本索引使用有界 UTF-8 切片并保留来源字节区间。旧来源索引不会因为
升级或普通保留型重建而自动重新切分，需要另行规划历史迁移。

## 评测

使用 [手动评测入口](../../apps/server/tests/eval/README.md) 检查真实模型的来源覆盖、
回答、失败率和耗时。确定性 fixture 用于契约与可靠性验证，不代表真实模型质量。
每轮报告、失败回复和程序化输出保存在本地忽略目录，不放入产品文档。

## Output budgets and worker deadlines

Memory processing defaults to an initial output budget of 16,384 tokens and a deployment ceiling of 65,536. Configure `MEMSTATION_MEMORY_MIN_OUTPUT_TOKENS`, `MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS` and `MEMSTATION_MEMORY_LLM_TIMEOUT_SECONDS` (default 300 seconds). The initial request uses the larger of the task's explicit budget and the configured minimum. A request above the configured maximum is rejected before inference; it is never silently reduced. Limits must satisfy `1 <= minimum <= maximum <= 262144`. Configure a ceiling supported by the actual upstream model.

Only an explicit length/max-tokens finish reason permits one retry of the same input at the configured ceiling. Both attempts share the deadline and their token usage is added. Partial output is never accepted as a complete memory. Schema/source-grounding correction remains separately bounded and never receives rejected output as evidence. Reasoning effort and output limits are part of the analysis checkpoint identity. Internal model adapters use at least the memory deadline, so the gateway's shorter provider timeout does not silently cap a worker call. Broker-backed summary/analysis calls use this generation deadline too; broker embedding and rerank calls retain the shorter provider timeout.

Manual retrieval, observed-history and QA evaluations are documented in [the evaluation guide](../../apps/server/tests/eval/README.md). Dataset files, selections, model outputs and reports remain under ignored `.agents/archive/` and `.artifacts/`; diagnostic cohorts are for locating mechanisms and are not representative benchmark scores.

Native images, audio and other attachments follow the selected model and transport capability policy. Supported media is attached to Summary/Fact requests; unsupported media becomes a text marker and cannot support a fact. See [Native media input](multimodal-input.md).

## Episode batch context

When semantic episodes are enabled, extraction reserves up to 1,024 bytes and
two neighboring source windows within the existing 6,000-byte / 12-source batch
limit. Each source byte remains primary once. Retained overlap is explicitly
`context_only`; every emitted record must also cite new primary evidence. This
lets the LLM cite an antecedent together with a later statement without emitting
an old-only observation again. It does not establish cross-session event identity.

Overlap keeps exact original byte/code-point spans, source dates, roles and
revision provenance. Attachment payloads are not replayed as text context.
Ambiguous antecedents remain uncertain; the model must preserve plans,
cancellations and completed outcomes. Prompt and batching policy changes
invalidate analysis checkpoints. These bounds and fixture tests establish
correctness, not a LOCOMO accuracy gain; promotion remains a manual paired
quality decision with fresh ingestion and a frozen reader/judge.
