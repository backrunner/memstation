<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="apps/manager/static/brand/memstation-dark.png" />
    <img src="apps/manager/static/brand/memstation.png" width="96" height="96" alt="MemStation" />
  </picture>
  <h1>MemStation</h1>
  <p><strong>统一模型入口，让记忆留在自己的基础设施中。</strong></p>
  <p>可自托管的 AI 网关、长期记忆与管理面板。</p>
  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-28634f" alt="Apache 2.0" /></a>
    <a href="https://github.com/backrunner/memstation/actions/workflows/ci.yml"><img src="https://github.com/backrunner/memstation/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="apps/server/Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.100.0-DEA584" alt="Rust 1.100.0" /></a>
    <a href="apps/manager/package.json"><img src="https://img.shields.io/badge/Svelte-5-FF3E00" alt="Svelte 5" /></a>
  </p>
  <p><a href="README.md">English</a> &nbsp; 简体中文</p>
  <p><a href="#快速开始">快速开始</a> &nbsp; <a href="#记忆如何工作">记忆链路</a> &nbsp; <a href="#文档导航">文档导航</a> &nbsp; <a href="CONTRIBUTING.md">参与贡献</a></p>
</div>

MemStation 连接 AI 客户端与模型服务，让有用的上下文跨对话保留。你可以查看一段对话如何变成记忆、修正提取结果，并控制后续请求如何检索和使用这些信息。

**当前范围：单实例自托管，支持 Personal、group 和 project 工作区。** [独立记忆服务](docs/contracts/memory-service.md) 提供事件摄取、Agent 权限、私有受众和来源删除。实际 Mimic 联调、组织、计费和生产量级性能仍需分别验收。

<a href="docs/assets/manager-preview.png"><img src="docs/assets/manager-preview.png" alt="Manager 总览：对话活动、记忆数量、任务队列和审计记录" width="1440" /></a>
<p align="center"><sub>当前 Manager 界面，使用仓库内的模拟测试数据。</sub></p>

## 为什么使用 MemStation

| 能力 | 具体支持 |
| --- | --- |
| **统一客户端入口** | 兼容 OpenAI Chat Completions、Responses、Anthropic Messages，支持流式与非流式，连接 OpenAI 兼容服务、Anthropic 和 Gemini。 |
| **有来源的长期记忆** | LLM 生成摘要、事实、画像和 Key Memory，以及事件、任务、流程、产物和实体，保留原文引用与事实历史。 |
| **可配置的召回** | 向量候选、有界图扩展，按语义相关度 × 重要性 × 时间衰减排序，通过上下文或记忆工具使用结果。 |
| **可查看、可修正** | 浏览对话、编辑记忆、检查关系、管理 Agent、配置模型、统计用量并重试后台任务。 |
| **部署在自己的环境中** | PostgreSQL 与 pgvector、Redis、上游密钥加密、API Key 哈希、事务 Outbox、可重试 Worker 和 OTel/OTLP。 |

可以使用云端模型、Ollama 等 OpenAI 兼容本地服务，或组合云端文本生成与本地 Embedding。模型名通过配置提供；自动记忆生成前，**必须配置摘要、分析和 Embedding 模型**。模型失败会重试，不使用规则生成语义记忆兜底。

<details>
<summary><strong>查看桌面与移动端的工作区记忆界面</strong></summary>

在选中的工作区内浏览、筛选和修正记录。

<img src="docs/assets/manager-memory.png" alt="Personal 工作区记忆列表：类型、来源跳转与筛选" width="1440" />

<img src="docs/assets/manager-mobile.png" alt="390px 手机视口下的同一工作区记忆列表" width="320" />

截图均为模拟数据，不包含私人对话。[本地重新生成](docs/assets/README.md)。

</details>

## 记忆如何工作

```mermaid
flowchart LR
  Client[AI 客户端与 Agent] --> Gateway[协议网关]
  Gateway --> Models[配置的模型服务]
  Gateway <--> Recall[记忆检索与注入]
  Gateway --> Conversations[对话持久化与 Outbox]
  Conversations --> Workers[Scheduler 与 Worker]
  Workers --> Memories[通过校验的记忆与证据]
  Recall <--> Memories
  Memories <--> DB[(PostgreSQL 与 pgvector)]
  Workers <--> Redis[(Redis)]
  Manager[管理面板] --> Admin[REST / GraphQL / gRPC]
  Admin --> Conversations
  Admin --> Memories
```

1. 网关归一化协议、检索上下文，并持久化对话和用量。
2. 会话结束写入 Outbox，Scheduler 与 Worker 生成摘要、分析事实和画像、合并 Key Memory，再生成向量。
3. 服务端校验结构、作用域和来源引用。检查点让重试复用已验证结果，版本校验保护人工修改。
4. 后续请求在授权范围内召回记忆，Manager 提供来源、历史和编辑入口。

纯 Rust 核心服务以单二进制提供 `serve`、`worker`、`scheduler`、`migrate`、`seed`、`extractor`、`reranker` 和 `eval` 等角色（零 Go、零 Python 运行时依赖）。SvelteKit Manager 独立运行，会话加密保存在服务端。完整能力与边界见[架构说明](docs/architecture/overview.md)、[LLM 生成](docs/architecture/llm-memory.md)和[图记忆](docs/architecture/graph-memory.md)。

[上下文选取](docs/architecture/memory-processing.md)优先保留 Key Memory、能补充原话的派生记忆和带来源的原文。网关逐条核对引文所属的会话修订和消息位置。其他发言中出现相同文字，不能据此省略事实。空间紧张时，网关保留首段和已有用户原话。只有已保留的完整对话中有逐字相同的助手回复，且腾出的空间能容纳更多相关原话时，才可省略较长的重复回复。调整后的字节数和估算 token 数都不得超过首轮结果。

有原文读取权限时，网关可根据已选摘要或事实的来源，批量核验原文，用剩余空间补入与当前问题直接相关的发言。若无法同时呈现同一来源窗口中后续的发言，就跳过这组补充。补充内容不替换已有文字，开销另计。详见[原文核验与预算](docs/architecture/memory-processing.md#linked-originals)。

同一次注入固定用户、工作区和索引代次，共享查询向量和实体查询。每路检索分别过滤类型并限制候选数。相关会话和事实版本按批读取，只有事实键、主体和适用范围一致的版本才能继承检索分数。[评测指南](apps/server/tests/eval/README.md#observed-history-replay)说明如何分别核对证据覆盖、被省略的回复、读者开销和问答正确率。

PostgreSQL [向量检索](docs/architecture/reranking.md#vector-candidates)校验访问范围、维度和就绪版本。可见范围内没有所需类型的节点时，直接跳过向量查询。近似索引返回不足时，在同一数据库快照内仅对符合条件的向量精确计算距离。

## 快速开始

开发工作流需要 Docker / Compose、Node.js **26.12.1** 和 pnpm **12.15.0**。devcontainer 提供 Rust **1.100.0**。

```bash
git clone https://github.com/backrunner/memstation.git
cd memstation
pnpm install --frozen-lockfile
pnpm dev
```

1. 打开 **http://127.0.0.1:5173**，连接 **http://127.0.0.1:8080**。
2. devcontainer 本地默认 admin token 为 `memstation-local-admin-token`，可通过 `MEMSTATION_ADMIN_TOKEN` 覆盖。
3. 配置 Provider 凭据，以及 chat、summary、analysis、embedding 模型；通过 seed 或管理界面创建用户和 MemStation API Key。
4. 测试自动记忆时，需同时启动 `worker` 和 `scheduler`。`pnpm dev` 启动基础设施、迁移、`serve` 与 Manager，不启动 Worker。

**需要包含 Worker 的完整本地栈？** 使用 [Compose 非破坏性启动流程](deploy/compose/DEVELOPMENT.md#start-a-full-local-stack)。Apple Container 与本地 HTTPS 见[本地调试指南](docs/guides/local-debugging.md)。开发默认配置用于本机访问；对外部署前需设置独立密钥、TLS、安全 Cookie 和 CORS，见[安全说明](SECURITY.md)。

## 接入客户端

OpenAI 兼容 Base URL 使用 `http://127.0.0.1:8080/v1`，填入 **MemStation API Key**。上游厂商密钥保留在服务端，模型名使用实例中已配置的值：

```bash
export MEMSTATION_API_KEY='your-memstation-api-key'
export MEMSTATION_MODEL='your-configured-model'

curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $MEMSTATION_API_KEY" \
  -H 'Content-Type: application/json' \
  -d "{\"model\":\"$MEMSTATION_MODEL\",\"messages\":[{\"role\":\"user\",\"content\":\"Remember that I prefer concise answers.\"}]}"
```

| 接口 | 入口 |
| --- | --- |
| Gateway | `/v1/chat/completions`、`/v1/responses`、`/v1/messages`、`/v1/models` |
| Memory REST | `/api/v1/memory/search`、`/api/v1/memory/keys` |
| 管理 | Admin REST、GraphQL Query/Mutation |
| gRPC | Gateway、Memory、Admin、Health；[protobuf 定义](apps/server/schemas/proto/memstation/v1/api.proto) |
| 健康检查 | `/health/live`、`/health/ready` |

## 文档导航

| 目的 | 文档 |
| --- | --- |
| 开发与贡献 | [快速开始](docs/guides/quickstart.md)、[本地工作流](docs/guides/local-debugging.md)、[贡献指南](CONTRIBUTING.md)、[工程规范](AGENTS.md) |
| 配置 Manager | [服务连接、会话与网络策略](docs/manager/connections.md)、[组件组织](docs/manager/components.md) |
| 理解记忆机制 | [架构](docs/architecture/overview.md)、[LLM 生成](docs/architecture/llm-memory.md)、[图关系与事实历史](docs/architecture/graph-memory.md)、[重排与本地 Metal KV](docs/architecture/reranking.md) |
| 工作区与多 Agent | [独立记忆服务契约](docs/contracts/memory-service.md)、[部署与接入说明](docs/contracts/independent-memory-integration.md) |
| 验证功能 | [CI 与测试](docs/guides/ci.md)、[检索评测](apps/server/tests/eval/README.md)、[LongMemEval 配对门禁](apps/server/tests/eval/EXTERNAL-MEMORY.md) |
| 部署与运维 | [Compose](deploy/compose/DEVELOPMENT.md)、[Kubernetes 基线](deploy/k8s)、[Nginx](deploy/nginx)、[Telemetry](deploy/otel)、[备份恢复](deploy/compose/BACKUP_RESTORE.md) |
| 开源范围 | [发布政策与许可边界](docs/guides/open-source.md)、[第三方声明](THIRD_PARTY_NOTICES.md) |

检索 Benchmark 作为本地、手动诊断，不进入默认 CI / nightly 红线。仓库分发原生 golden dataset，LOCOMO 和 LongMemEval 等外部数据单独下载。确定性测试向量只验证评测链路，不代表真实模型召回质量。

真实模型质量和生产量级延迟仍需持续验证。评测应分别记录召回、回答质量、评分协议和失败，不能用小样本或确定性 fixture 代替整体效果。复现入口见 [评测指南](apps/server/tests/eval/README.md)；每轮验证报告、生成 JSON 和开发归档保存在本地忽略目录。

## 参与贡献

欢迎[报告问题](https://github.com/backrunner/memstation/issues/new/choose)、提出改进或提交范围清晰的 PR，附上复现步骤和模拟数据，详见[贡献指南](CONTRIBUTING.md)。安全漏洞请[私下报告](https://github.com/backrunner/memstation/security/advisories/new)。

## 开源许可证

采用 [Apache License 2.0](LICENSE)，版权及第三方说明见 [NOTICE](NOTICE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。允许按许可条款商业使用、修改与再分发，包含明确的专利授权，参见[官方许可原文](https://www.apache.org/licenses/LICENSE-2.0)。

内置字体保留 SIL OFL 1.1，依赖保留各自许可证。模型权重和云端模型服务不随项目提供。LOCOMO 外部数据采用 CC BY-NC 4.0，不随仓库分发，也不转为 Apache-2.0。

代码组织：`apps/server` 按 4 层架构（`core` / `storage` / `inference` / `runtime`）组织 11 个 Rust crate 于 `apps/server/crates/`，协议契约统一放在 `apps/server/schemas/`；Manager 组件区分基础控件、布局、内容与业务模块。开发规范见 [AGENTS.md](AGENTS.md)。
