# MemStation

v1 面向个人自托管，单实例完整交付 AI 网关、记忆服务和管理面板。保留工作区和多 Agent 隔离，多租户、计费与集群化留待后续。本规范优先于历史计划。

## 通用规则

- **只维护当前契约。** 允许破坏性变更，同步更新服务端、协议、Manager、SDK、脚本、夹具、测试与文档。拒绝旧输入，移除旧路径、兼容别名和双轨实现，禁止隐式补齐身份或静默回退。
- **保护已有数据。** 清理代码不授权删除运行数据或评测证据。保留历史事实、来源、替代链和时间查询。对外协议适配、重试与故障降级遵循现行契约。
- 依赖和镜像锁定明确版本，新增或升级时选最新稳定版，禁止 `latest`。同步清单、锁文件、兼容性说明和回归结果。运行时模型名配置化。
- 本文件只写长期规则。里程碑、运行方式或门禁变化时同步相关规则、根 README 和正式指南。`docs/` 只放指南、契约与发布素材。
- 计划、逐轮报告、生成的评测 JSON 和验证截图放 `.agents/archive/`，迁移时保留原文和来源清单。原始回复、外部数据集和凭据留在 `.artifacts/` 等私有目录。不得强制入库，公开文档不得链接本地归档。

## 目录与职责

`apps/server/` 是唯一业务核心。以单个 `memstation` 二进制交付，各角色可独立运行。服务端和评测用 Rust，仓库不引入 Go 或 Python。按职责组织模块，测试跟随 crate，跨协议测试放 `memstation-transport`。

| `apps/server/crates/` | 边界 |
| --- | --- |
| `core/` | 领域、配置、服务编排。Service 不拼 SQL。 |
| `storage/` | 缓存、事务、持久化。SQL 和向量访问经过 `memstation-store` trait 与 `VectorStore`。 |
| `inference/` | 上游适配、抽取、本地推理。每个适配器须有契约测试。 |
| `runtime/` | CLI、Worker、调度、协议。Handler 和 resolver 只做协议转换，跨层用显式 DTO。 |

- [网关](docs/architecture/overview.md)统一处理 OpenAI Chat Completions、Responses 和 Anthropic Messages，上游支持 OpenAI、Anthropic、Gemini。流式与非流式均保留内容块、工具调用与结果、协议元信息和用量。
- REST、gRPC 和 GraphQL（仅 Query、Mutation）共用服务层。[协议定义](apps/server/schemas/)与实现同步，生成代码不手改。数据库只用[版本化 SQL 迁移](apps/server/migrations/)，禁止运行时自动建表。

## 权限与一致性

- 业务数据显式绑定 `user_id` 和工作区。[服务端鉴权](docs/contracts/memory-service.md)区分 Actor 与 Agent，私有分区同时校验 Agent 授权和输出受众。消息内容不能授予权限。取 top-k 前过滤，重排后复核来源与权限。工具、缓存、任务和重建遵守相同隔离规则。
- 数据面用 MemStation API Key，按 Key 和用户限流。Key 明文只显示一次，只存前缀与哈希。上游密钥用 AES-256-GCM 加密并支持轮换。管理凭据不得用于数据面。日志不写完整提示词、密钥或敏感个人信息，对外不暴露堆栈。
- 登录登出、密钥与授权变更、配置修改、记忆编辑与删除及工具写入须审计。写工具默认关闭，仅用户显式启用后可写白名单 Key Memory，不得直接改事实。
- 显式结束、超时、消息或 token 阈值触发的封存须去重。事务内复核超时，业务写入与 outbox 原子提交，保留锁顺序与版本校验。任务有唯一键、可重试且幂等。外部调用有超时、重试策略和指标。
- 写后主动失效 Redis L2 并通知各实例清理 L1。缓存须有 TTL，不能靠过期保证一致性。

## 记忆处理与检索

- [处理策略](docs/architecture/memory-processing.md)在服务端和 Worker 保持一致。`generative`、`lightweight`、`hybrid` 共用来源和校验规则，先独立索引原文，片段中性评分。混合模式保留固定抽样、预算和 `deferred` 状态。
- 轻量编码器只输出有精确原文区间的实体提及和路由信号，不推断身份或事实。摘要、画像、事实提取与替代、Key Memory 合并由[配置的 LLM](docs/architecture/llm-memory.md)完成。禁止用关键词或模板生成事实。
- 模型失败走任务重试，不切换策略或伪装空记忆。ReAct 工具轮数上限设为 2–3 轮，限制时间和 token，失败仅可回到同样受验证的单轮 LLM 抽取。
- [图记忆](docs/architecture/graph-memory.md)统一用 `MemoryNode`、`MemoryRelation` 和 `MemoryEmbedding`。事实替代同步当前版本和 `supersedes` 边。Embedding 按部署配置，换模型须重嵌入并切换索引。按 revision 防止旧任务覆盖，只检索就绪向量。
- [检索与排序](docs/architecture/reranking.md)复用 `MemoryEngine`，结合向量与词法候选、相关性、重要性及时间衰减。在线图查询限定用户、候选集和深度，默认 1–2 跳。存储后端不得另写业务排序。

## Manager

- `apps/manager/` 是独立 SvelteKit 应用。区分 Target、Workspace、账号和 Agent。通过 `+page.server.ts` 或同源 API 获取必要数据。[服务端会话](docs/manager/connections.md)的 Cookie 设置 HttpOnly、SameSite，生产启用 Secure。浏览器不得保存 admin token。
- 通过 `#lib/` 复用 [Bits UI 共享组件](docs/manager/components.md)，基础组件不依赖业务页面。使用 `Button`、`TextInputField`、`TextareaField`、`SelectField`。工作区搜索用 `WorkspacePicker`，筛选与折叠用 `FilterToolbar`、`CollapsibleSection`，禁止页面自写 `details/summary`。
- 默认浅色、紧凑，兼顾暗色。沿用全高侧栏、粘性工具栏和[共享布局变量](apps/manager/src/lib/styles/app.css)，页面不重复加边距。列表用 `.record-list`，优先从页头打开创建弹窗。并列信息用 `MetadataRow`，禁用圆点拼接、嵌套卡片、装饰徽章、渐变和悬浮位移。
- 搜索、结果与主操作优先，次要筛选和原始 JSON 按需展开。去掉重复说明，保留标签、可访问名称、权限、风险和恢复提示。危险操作二次确认。
- 切换上下文保留适用筛选、保护草稿、隔离迟到响应。收起后仍提交表单值，校验失败自动展开并聚焦。支持键盘、焦点管理和减少动态效果。移动触控至少 44px，文本输入至少 16px，短屏弹窗可滚动，保存栏不遮字段。

## 记忆评测

改记忆类型、排序、关系扩展、注入或时间规则前，先更新[评测夹具](apps/server/tests/eval/testdata/)、smoke 预期和回归测试。仓库黄金集、LOCOMO 和 LongMemEval 复用生产检索链路。[评测方法](apps/server/tests/eval/README.md)随代码维护，编排放 `scripts/eval/`。

1. **防泄漏。** 只摄取声明的原始来源。规划、检索、选证和回答只用当前问题与授权记忆，来源按请求映射为临时不透明 ID。标准答案仅给冻结评分器，标注证据只做事后诊断。类别、历史判分和样本 ID 不进模型、不决定路由。禁止按题目、人物或数据集写规则、派生查询、造记忆或缓存答案。
2. **先冻结。** 离线失败集只定位问题。筛选默认按类别分层随机抽至少 200 题，冻结计划、基线与同代码复跑的哈希、候选指纹、单项与组合依赖、模态、模型、判分协议、调用和 token 预算。优先复用快照，不默认重跑全量。调优期间禁读封存保留集。
3. **完整配对。** 先验证原文摄取完整且向量可召回。跑完冻结样本，失败和执行错误计入分母，禁止选择性重试、删题、改答案或择优重判。保留逐题翻转、分组、长尾、稳定题、分数分解和实际用量。预算变化另立计划。
4. **控制变量。** 读者比较用 `frozen_reader_comparison` 固定两版提示词哈希，逐字保留上下文和来源映射。布局比较用 `same_selected_records` 核对完整记录、映射和最终输入，不得留空或扩窗。区分观察与解释，允许计算，禁止补造事实。
5. **分开报告。** 区分检索与答题、纯文本与图片或图片描述、开发集与未见集。空记忆、全文和 oracle 仅作独立诊断。外部复评保留严格原分，另列协议与模型差异。
6. **保留候选。** 验证通过的改进直接进入唯一正式路径，不加质量开关。用冻结代码和数据对照。未经用户明确要求，不因退步、无收益或未通过验收删除或回退候选。保留改动、快照和失败证据，分别报告单项与组合的收益、退步及待验证项。

### 基线替换

替换前必须执行 [LOCOMO 离线验收](scripts/eval/check-locomo-candidate.sh)。`REPORTS` 指向报告路径列表 JSON，使用绝对路径和全新输出目录。仅与代码、报告匹配且 `replacement_eligible=true` 的验收记录可用于替换。`screen` 和直接差分仅供诊断。

```sh
MEMSTATION_ENFORCE_BENCHMARKS=true bash scripts/eval/check-locomo-candidate.sh \
  --plan "$PLAN" --plan-sha256 "$PLAN_SHA256" --candidate-reports "$REPORTS" --out "$NEW_DIR"
```

- 两种替换均须至少 200 题、每类至少 15 题。已正确题退步率不得显著超过重复噪声，任一类别不得显著净退步。单题翻转仅作诊断。漏题、执行错误、摄取不完整、协议不符或超预算直接不通过。
- `replacement` 要求精确双侧 McNemar `p < 0.05`，净增益超过重复基线净波动。`cost_reduction` 要求读者输入 token 减少，净损失不显著且不超过重复波动。
- [LongMemEval](apps/server/tests/eval/EXTERNAL-MEMORY.md#check-paired-longmemeval-results) 用 `memstation eval longmemeval-guard` 核对完整标注、输入指纹、分组、长尾和稳定题，单列相同输入的翻转。

## 验证与提交

按改动从仓库根目录选择检查。自动执行范围见 [CI 工作流](.github/workflows/ci.yml)，环境与手动回归见[验证指南](docs/guides/ci.md)。

| 改动 | 检查 |
| --- | --- |
| Rust | `bash scripts/ci/rust/format.sh --check`、`bash scripts/ci/rust/lint.sh`、`(cd apps/server && cargo test --workspace --locked)` |
| 协议与存储 | `pnpm test:contract`、`bash scripts/ops/check-atlas-migrations.sh`、`bash scripts/ci/integration/check-storage.sh` |
| Manager | `pnpm lint`、`pnpm test`、`pnpm --dir apps/manager build`、`pnpm test:e2e:manager` |
| 可靠性 | `pnpm test:recovery`、`pnpm test:backup:dry-run`。完整恢复演练见 `scripts/ops/`。 |

- Atlas 与存储测试各用独立空 PostgreSQL 库（含 pgvector），另备专用 Redis。禁止连接已有部署。新增 Manager 模块补 Vitest、覆盖率和 Playwright 桌面与移动端回归。
- 不放宽正确性、生成一致性、覆盖率和恢复演练门禁。诊断上传可容错，短期保留。默认 CI 和 nightly 不跑 benchmark，评测只检查无模型契约。若恢复定时回归，仅同分支同提交上次成功时可跳过演练，保留手动强制运行。
- 运维保留 OTel、OTLP、结构化日志、`/health/live` 和 `/health/ready`。P95 目标为非流式额外开销 `<150ms`，流式首包额外开销与检索各 `<250ms`，摘要 `<60s`，分析 `<120s`。积压在 15 分钟内恢复。
- 按主题提交，沿用签名配置。标题用 `type: message`，小写英文前缀，冒号后一个空格。按[贡献指南](CONTRIBUTING.md)执行发布前检查，说明实际验证范围和未通过项。
