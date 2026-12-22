# sub-bot

一个用 Rust 写的**本地编码 agent 服务**，架构仿照 [pi coding-agent](https://github.com/badlogic/pi-mono)。它内置 read / write / edit / ls / grep / find / bash 等编码工具（grep / find 在进程内嵌入 ripgrep 引擎，无需安装 `rg`），不绑定具体项目，供其它 bot 通过 HTTP+SSE 或 stdio JSONL RPC 调用。

- 仅支持 macOS 和 Linux（Ubuntu 等），单个二进制，TLS 用 rustls，不依赖 OpenSSL
- 每个 bot 一个 token，token 映射到允许使用的 profile；会话互相隔离，每个会话有独立的工作目录（cwd）
- OpenAI / Anthropic API key 从文件、macOS Keychain 或环境变量读入进程内存，不会通过任何接口返回，也不会写进日志；`sub-bot keys set` 可代为保存 key
- 可选的 MCP 客户端：profile 通过 `mcpServers` 挂载 stdio / streamable HTTP MCP 服务器，工具以 `mcp__<server>__<tool>` 提供给模型，崩溃自动重启，见「MCP 服务器」
- 可选的工具调用审批（`toolApproval`）：执行前按策略 allow / ask / deny，ask 时暂停等待调用方通过 HTTP / RPC / CLI 批准，见「工具调用审批」
- 设计细节见 [DESIGN.md](DESIGN.md)；许可证 `MIT OR Apache-2.0`，第三方声明见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)

> 状态：**v0.14.1**。CLI 会自动读取默认配置文件，`run` / `rpc` 可直接使用其中的 profile；`ask --model` 现已在新建服务端会话时生效。跳过自动加载可用 `--no-config`。见「快速开始」与 [CHANGELOG.md](CHANGELOG.md)。

## Claude (Anthropic)

同一服务可同时加载 `openai`、`anthropic` 和离线 `faux`。例如在现有配置中加入：

```json
{
  "defaultProvider": "openai",
  "providers": {
    "openai": { "apiKeyFile": "keys/openai.key" },
    "anthropic": { "apiKeyFile": "keys/anthropic.key" }
  },
  "profiles": {
    "claude": {
      "provider": "anthropic",
      "model": "claude-sonnet-4-5",
      "reasoningEffort": "high",
      "workspaceRoots": ["./work"]
    }
  }
}
```

将 `claude` 加入调用方的 `clients[].profiles`。密钥文件建议 `chmod 600`；所有配置中的 `apiKeyFile` 相对路径都相对于配置文件目录。

- Anthropic key 优先级：`--anthropic-key-file` > `ANTHROPIC_API_KEY_FILE` > `providers.anthropic.apiKeyFile` / `apiKeyKeychain` > `ANTHROPIC_API_KEY` > 受管存储（`sub-bot keys set` 写入的位置）。
- OpenAI key 优先级：`--openai-key-file` > `OPENAI_API_KEY_FILE` > `apiKeyFile` / `providers.openai.apiKeyFile` / `providers.openai.apiKeyKeychain` > `OPENAI_API_KEY` > 受管存储。顶层 `apiKeyFile` 仍只代表 OpenAI，两个配置别名若同时设置必须一致；`apiKeyFile` 与 `apiKeyKeychain` 只能二选一。详见「API key」与「密钥存储：macOS Keychain 与 `sub-bot keys`」。
- 可选 `providers.<id>.baseUrl`；`OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` 环境变量优先于配置。
- 选择顺序：会话 JSON `provider` > profile `provider` > 有效模型名以 `claude-` 开头时推断 Anthropic > 默认 provider。默认 provider 为显式 `--provider`（或 `SUB_BOT_PROVIDER`）> `defaultProvider` > `openai`。`run` / `rpc` / `ask` 的显式 `--provider` 也作为会话覆盖；已有 sessionId 的 ask 继续原会话。
- 启动必须能加载默认 provider 与全局默认模型推断出的 provider 的默认账号，以及每个 profile 解析出的 provider 下 profile 自己的账号（`account`，未写时为该 provider 的 `defaultAccount`）；缺少 key 即安全失败。只经由 profile 以命名 `account` 使用的 provider 不要求其默认账号。其它账号（其它 provider 声明了来源的 default 账号、未被 profile 引用的命名账号）加载失败只 warn 并上报 `account_unavailable`，无来源的 default 账号直接跳过。后续会话选择未加载 provider 返回 400，并提示配置来源；`faux` 始终可用。多账号见「同一 provider 多账号」。
- 未指定模型的 anthropic 会话默认用 `claude-opus-5-6`（v0.14.4 起）；`deepModel`（默认固定 `claude-fable-5-1`）/ `autoRoute` / `routerModel` 控制 standard / deep / auto 路由，见「动态推理强度与模型路由」。
- `api` / `defaultApi` 仅用于 OpenAI。Anthropic 按模型选择 adaptive effort、effort + extended-thinking budget 或纯 budget，详见「模型与推理强度」。

`sub-bot models --json` 与 `GET /v1/models` 合并所有已加载 provider 的目录（每个 provider 查其默认账号），每个模型都有 `provider` 与 `account` 字段。`models --provider anthropic` / `/v1/models?provider=anthropic` 只查询指定 provider；对话模型 / 日期快照过滤仅作用于 OpenAI，`--all` / `?all=true` 关闭过滤。`/v1/profiles` 返回每个 profile 解析后的 provider。LLM issue 的 scope 包含 provider，所有加载的 key 都加入 reporter 脱敏列表。

> Anthropic Messages API 已接入：支持 SSE 工具调用、签名 thinking 回放、prompt caching、分页模型目录及共享瞬态重试策略。

## 持久化、重启恢复与 issue 路由

仅 `serve` 打开持久化 journal store：异步 task 状态和待投递 webhook 自动写入 `<dataDir>/state` 下的 `tasks.jsonl` / `deliveries.jsonl`，不依赖 SQLite。`--data-dir PATH` 优先于配置；默认是系统数据目录的 `sub-bot`，不受 `--session-dir` 影响（会话 JSONL 默认在 `<dataDir>/sessions`，见「会话持久化与恢复」）。目录权限为 0700，文件为 0600；一个目录仅供一个服务实例使用。记录包含任务结果和 webhook payload，请按敏感业务数据保护。

默认目录按顺序选择：`BaseDirs::data_local_dir()/sub-bot`；系统目录不可用时使用非空且为绝对路径的 `$XDG_DATA_HOME/sub-bot`；否则 Unix 使用 `std::env::temp_dir()/sub-bot-<euid>`（非 Unix 为 `temp_dir()/sub-bot`）。回退时会警告一次，建议设置 `--data-dir` 或配置 `dataDir`（默认日志目录也使用该回退链，日志可用 `--log-dir` 单独指定）。临时回退目录按需以 0700 创建；Unix 上已有目录必须属于当前有效 UID，且不能允许组/其他用户写入，也不能是符号链接，否则 store、socket 和日志访问会返回错误，不会自动修复权限。临时目录可能被系统清理，持久服务应显式配置稳定的数据目录。

```json
{
  "dataDir": "/var/lib/sub-bot",
  "shutdownGraceSecs": 10
}
```

`run`、`rpc`、`models` 使用内存 store，不获取 `<dataDir>/state/lock`，不读写服务端 task / delivery journal，也不恢复服务端任务或续投 webhook。`run` 和 `rpc` 可以与 `serve` 使用同一 `dataDir` 和 `sessionDir` 新建会话；历史分别写入 `local`、`stdio` 和 HTTP client 名下的 UUID 文件。**同一 owner / ID 的 JSONL 没有跨进程锁，不要并发恢复并写入同一个会话文件。**

启动时压缩日志、清理超过 `taskTtlSecs` 的结果。最后一个不完整行会被忽略；完整行损坏时，原文件重命名为 `<name>.corrupt-<unix_ms>`（0600），恢复损坏行之前的记录，并上报 error issue `store_corrupt`。上次处于 queued/running 的任务不会重新执行工具，而是标记 failed，error 为 `interrupted by restart`，并上报 client/task 范围的 error issue `task_interrupted`。任务仍可由所属 client 通过 `GET /v1/tasks/{id}` 查询，直到 TTL 到期。

待投递 webhook 继续原来的 `deliveryId` 和尝试次数；接收端必须按 ID 去重（至少一次投递，不保证恰好一次）。日志不保存 webhook 签名密钥，重启时按 URL 从当前配置重新解析；目标已删除（包括未保留到配置的请求级 callback URL）则标记 failed 并上报 issue。请在当前 client 的 webhook 配置中保留需要恢复的 callback 目标。

SIGINT/SIGTERM 阻止新任务、取消运行中的 agent，并在 `shutdownGraceSecs`（默认 10 秒）内等待任务、issue reporter 和 webhook 投递队列；超时未完成的投递留在日志中，下次启动恢复。会话聊天历史逐条写入会话 JSONL，重启后按 ID 访问即可恢复（见「会话持久化与恢复」）；被中断的运行不会自动重新执行。

同步 `POST /v1/chat`、SSE 和会话运行也订阅所属 client 配置中接受 `issues` 的 webhook，遵守 `events` / `minSeverity`。运行结束后保留短暂订阅宽限期；取消订阅后路由缓存至少保留 `alerts.dedupWindowSecs`，已聚合 issue 还携带原始路由快照。因此窗口结束时的 `count > 1` 汇总仍到原 client，不会广播给其它 client（管理员全局 alerts 保持独立）。

## 会话持久化与恢复

### 存储位置与开关

`serve`、`run`、`rpc` 默认把每个会话写成一个 JSONL：`<sessionDir>/<client>/<UTC 时间>_<sessionId>.jsonl`。`<sessionDir>` 的选择顺序：`--no-persist-sessions`（不持久化）> `--session-dir` / `SUB_BOT_SESSION_DIR` > 配置 `persistSessions: false`（不持久化）> 配置 `sessionDir` > `<dataDir>/sessions`。

```json
{ "dataDir": "/var/lib/sub-bot", "sessionDir": null, "persistSessions": true }
```

- `<client>` 子目录：HTTP 为配置中的 client 名，`run` 固定为 `local`，`rpc` 固定为 `stdio`。`models`、`ask`、`keys` 等命令不读写会话目录。
- 目录 0700、文件 0600（与 dataDir 其它内容一致；临时回退 dataDir 同样检查属主和权限）。文件包含完整对话（工具输出、调用方覆盖的系统提示），请按敏感数据保护。
- 不自动清理：`DELETE /v1/sessions/{id}?purge=true` 删除单个会话，或自行定期清理（例如 `find <sessionDir> -name '*.jsonl' -mtime +30 -delete`）。`/v1/chat` 自动创建的临时会话同样落盘。
- 每条消息在加入上下文时立即追加写入（用户消息、助手消息、工具结果），不再等运行结束；进程崩溃最多丢失正在写的那一行。

文件格式沿用 pi 的会话树（`id` / `parentId`），向后兼容：
- header `{"type":"session","version":2,"id","profile","timestamp","meta":{...}}`；`meta` 记录重建会话所需的信息：`client`、`provider`、`account`、`model`、`explicitModel`、`api`、`cwd`、`sessionRoot`、`requestedReasoningEffort`、`reasoningEffort`、`routing`、`tools`、`systemPrompt` / `appendSystemPrompt`（仅调用方覆盖时）、`systemPromptSha256`、`callerTools`（只有名字）、`ephemeral`、`toolApproval`（仅请求里给了会话级审批策略时）、`title`（第一条用户消息预览）。
- `{"type":"session_info","id","timestamp","meta":{...}}`：元数据更新（模型路由确定、推理强度修改、标题），不进入树，后写覆盖先写。
- `{"type":"compaction",...,"summary","firstKeptEntryId","tokensBefore","tokensAfter"}`：见「上下文压缩」。
- v1 文件（没有 `meta` / `session_info` / token 字段）照常加载：profile 取 header，模型可从最后一条助手消息恢复。没有 `cwd` 时使用当前 profile 的默认目录；旧文件没有 `sessionRoot` 时按照当前规则推导。成功恢复后通过一条 `session_info` 固定这两个路径，不覆盖旧 header。

### 重启后恢复（rehydrate）

HTTP 上任何会话路由（`GET/PATCH/DELETE /v1/sessions/{id}`、`/messages`、`/prompt`、`/events`、`/abort`、`/compact`，以及带 `sessionId` 的 `/v1/chat`）遇到不在内存里的 ID 时，会从**同一 client** 的会话目录加载它，然后照常处理；其它 client 的会话一律 404。ID 必须是规范的小写 UUID，否则直接 404、不访问磁盘（防止路径穿越）。成功时记 info 日志 `session rehydrated from disk`（`session_id`、`messages`、`compacted`、`repaired_tool_calls`、`elapsed_ms`）。

- 恢复的内容：上下文（压缩后的摘要 + 保留消息；tool_use / tool_result 配对原样保留，Anthropic 签名 thinking 块原样回放，压缩保留的消息除外，见「上下文压缩」）、profile、已保存的 `cwd` / `sessionRoot`、provider / account、已确定的模型路由（不会重新路由，depth 不能再改）、请求的推理强度（按模型重新解析）、工具列表、调用方的系统提示覆盖、chat 会话的短 TTL。系统提示按当前 profile 和保存的上下文边界重新构建（与创建时不同会记 info 日志）。之后的消息追加到同一个文件。
- 恢复时按**当前** `allowedWorkspaceRoots` 策略重新校验 cwd。目录消失、被重定向、已不允许，或保存的 `sessionRoot` 无效 / 超出当前边界，都会拒绝恢复；允许范围放宽时也不会加载保存边界之外的指令。
- 不恢复：调用方回调工具（`callbackUrl` / token 不落盘，记 WARN）、中断的运行（不会自动重新执行）、等待中的工具调用审批（见下条）。
- **工具调用审批**：恢复的会话按**当前** profile（或全局）`toolApproval` 重新建立审批闸门，创建时请求里的会话级 `toolApproval` 随会话持久化并继续叠加（重启不会放宽策略）。等待中的审批只在内存里：重启时正在等待审批的工具调用没有结果，按下面的崩溃修复补上 `interrupted` 错误结果（工具没有执行），之前的 `callId` 决定会返回 404。
- 恢复的会话计入 `maxSessionsPerClient`（满了返回 429）。不能恢复（文件损坏、profile / cwd / 模型 / 账号不再被允许、provider 未加载）返回 **409** `session cannot be resumed: ...`。
- **崩溃修复**：如果最后一条助手消息里有工具调用没有结果（例如工具执行中进程退出），恢复时为每个缺失的调用追加一条错误工具结果 `interrupted: sub-bot restarted before the tool finished`，记 WARN 并上报 warn 级 issue `tool_interrupted`；崩溃留下的不完整末行会被截掉（WARN）。
- 同一个会话不要同时在两个进程里使用（例如服务里的会话和 `run --resume` 同时写同一个文件）。

### CLI 与 RPC

```bash
sub-bot run --json "分析 src/ 的结构"          # {"sessionId":"…","cwd":"/work/app","sessionRoot":"/work","persisted":true,"resumed":false,…}
sub-bot run "分析 src/ 的结构"                  # stdout 只有回复；stderr 打印 [session] <id>
sub-bot run --resume <id> "继续，补上测试"       # 读取 <sessionDir>/local/<…>_<id>.jsonl，追加写入
sub-bot rpc --resume <id>                       # <sessionDir>/stdio/；get_state 返回 sessionId / cwd / sessionRoot / persisted
sub-bot ask --resume <id> "继续"                # --resume 是 --session 的别名；服务重启后由服务端按需恢复
```

`run --resume` / `rpc --resume` 时 profile、模型、provider、账号、depth 都来自记录（命令行同名参数被忽略），`--cwd` 若提供则必须匹配已保存的目录，`--reasoning-effort` 作为粘性修改生效，审批照常按 profile 策略进行（`run --resume --auto-approve`、`ask --resume --auto-approve|--auto-deny` 可同时使用）；`--no-persist-sessions` 或 `persistSessions: false` 时 `--resume` 直接报错。

### 列表与删除

```bash
curl -s 'localhost:7878/v1/sessions?limit=20' -H "Authorization: Bearer $T"
# {"sessions":[{"sessionId":"…","profile":"coder","provider":"anthropic","account":"default","model":"claude-opus-5-5","cwd":"/work/app","sessionRoot":"/work",
#   "createdAt":1767225600000,"updatedAt":1767229200000,"messageCount":12,"inMemory":false,"running":false,"persisted":true,"ephemeral":false,
#   "title":"给 src/lib.rs 加单元测试…"}]}
curl -X DELETE "localhost:7878/v1/sessions/$SID" -H "Authorization: Bearer $T"              # {"deleted":true,"inMemory":true,"purged":false}
curl -X DELETE "localhost:7878/v1/sessions/$SID?purge=true" -H "Authorization: Bearer $T"   # 同时删除 JSONL：{"deleted":true,"inMemory":false,"purged":true}
```

- 列表合并内存会话与磁盘会话（按 ID 去重，内存优先），按 `updatedAt` 倒序，`limit` 默认 50（1–1000）；时间为 Unix 毫秒，磁盘会话的 `updatedAt` 是文件修改时间，`messageCount` 是当前上下文（压缩后）的消息数。列表只读文件，不会加载会话；旧文件的 `sessionRoot` 在首次恢复前可能为 `null`。
- `DELETE` 默认只删内存会话，JSONL 保留，之后按 ID 仍可恢复；运行中的会话会被中止，写完最后的消息之后才返回（最多等 2 秒）；只在磁盘上的会话也返回 200（`inMemory:false`）。`?purge=true` 同时删除 JSONL（之后 404）。

## 上下文压缩

长会话在接近模型上下文窗口时自动压缩：较早的消息被模型摘要成结构化总结，最近的消息原样保留（参照 pi coding-agent `core/compaction`）。

### 配置

```jsonc
{
  "compaction": {                 // 全局默认
    "enabled": true,              // 自动压缩开关（手动 compact 不受影响）
    "thresholdPct": 80,           // 估计 token > contextWindow × 80% 时压缩（1–100）
    "keepRecentTokens": 20000,    // 原样保留的最近消息量（token 估计，0–1000000）
    "model": null,                // 摘要用的模型（同一 provider），null = 会话当前模型
    "maxSummaryTokens": 4000      // 摘要调用的输出上限（256–64000）
  },
  "profiles": {
    "coder": {
      "contextWindow": 200000,              // 可选：覆盖内置窗口表（>= 1000）
      "compaction": {"thresholdPct": 70}    // 可选：逐字段覆盖全局设置
    }
  }
}
```

内置上下文窗口：`gpt-6.2-astra` / `gpt-6.2-sol` / `gpt-6.3-astra` 为 1,050,000（与下面的计价分档无关）；其它模型沿用保守值：Claude（已列出的 4.x / 5.x）200k；其它 gpt-5.x / gpt-6.x 400k；gpt-4.1 1M；o 系列 200k；其它 128k。窗口包含输出，压缩阈值留出了回复空间。

### 触发与估计

每次模型调用之前（包括同一次运行中工具调用之后的调用）估计上下文 token：最近一条成功助手消息报告的用量（`totalTokens`，即 input + cacheRead + cacheWrite + output，OpenAI 的 input 已含缓存）加上之后消息的 chars/4 估计；没有可用用量（或用量来自压缩之前）时用系统提示 + 工具声明 + 全部消息的 chars/4。估计值超过阈值且存在可压缩的部分时压缩。

### 算法

- **切点**：从最新消息往回累计约 `keepRecentTokens`。只在用户消息或助手消息之前切，绝不切在工具结果上，切点之后的每个工具结果，其工具调用也必须在切点之后（不拆开 tool_use / tool_result）。优先切在用户消息边界（保留完整回合）；预算点之后没有用户边界时才切在助手消息之前（该回合开头的用户消息进入摘要）。整个上下文不超过 `keepRecentTokens` 或没有可切的位置时不压缩。
- **摘要**：用会话模型（或 `compaction.model`）做一次不带工具的调用，固定的摘要系统提示，要求输出结构化总结：Goal、Constraints & Preferences、Progress（Done / In Progress / Blocked）、Key Decisions、Files Touched、Open Questions、Next Steps、Critical Context。被摘要的消息序列化成纯文本：thinking 截断后作为纯文本，**签名和 redacted thinking 不会发给摘要模型**；工具结果截断到 2000 字符；附带从 read/edit/write 调用里提取的文件列表。已有摘要时把它放进 `<previous-summary>` 一并更新，摘要是累积的。
- **新上下文** = [摘要用户消息（`The conversation history before this point was compacted into the following summary: <summary>…</summary>`）] + 保留的消息。保留消息的文本、工具调用和工具结果不变（tool_use / tool_result 配对完整），但**发给模型的上下文里去掉了它们的 thinking 块**（`thinking` 与 `redacted_thinking`）：Anthropic 把 thinking 签名绑定到该块之前的整段对话，压缩用摘要改写了前缀后，这些签名会被拒绝（HTTP 400 `Invalid signature in thinking block … bound to a different conversation`）。只剩 thinking 的助手消息（没有文本和工具调用）从上下文中去掉。压缩之后新产生的消息保留自己的 thinking，直到之后某次压缩把它们作为保留消息（届时同样去掉）。
- JSONL 里旧消息原样保留（包括 thinking 块和签名），追加一条 `compaction` 条目（`firstKeptEntryId` = 保留部分第一条消息）；重启后恢复按同样规则重建，得到与在线会话相同的压缩后上下文。0.10.0 压缩过、之后每次调用都 400 的会话用 0.10.1 恢复后即可继续。
- 摘要调用的用量在 compaction 结束事件的 `usage` 里，并计入 `run --json` 的 `totalUsage`。
- **自动压缩失败**：记 WARN、上报 warn 级 issue `compaction_failed`（details：`reason`、`model`、`tokensBefore`、脱敏后的错误摘要），本次调用不压缩、照常继续（若随后超出 provider 的上下文，仍按原样报 `llm_context_overflow`）；60 秒内不再自动重试。abort 会取消进行中的摘要调用。

### 手动压缩

```bash
curl -X POST localhost:7878/v1/sessions/$SID/compact -H "Authorization: Bearer $T" -d '{"instructions":"重点保留失败测试的信息"}'
# {"compacted":true,"tokensBefore":152340,"tokensAfter":23810,"summaryChars":3120,"firstKeptEntryId":"3f9a1c2e","durationMs":8421,"usage":{…}}
# RPC
{"id":"9","type":"compact","instructions":"重点保留失败测试的信息"}
```

请求体可省略。会话正在运行 ⇒ **409**（RPC 为 `success:false`）；没有可压缩的内容 ⇒ 200 `{"compacted":false,…}`；摘要调用失败 ⇒ **502**（上下文不变）。手动压缩期间会话视为运行中：新消息排队，压缩结束后按顺序执行（会话在此期间被删除或服务关机时不再执行）。有工具调用在等待审批时会话也在运行中，所以手动压缩同样返回 409；自动压缩只在模型调用之前进行，不会与审批等待或工具执行重叠。

### 事件与日志

SSE、RPC、`ask --json` 的事件流上：

```json
{"type":"compaction","reason":"auto","phase":"start","tokensBefore":165000}
{"type":"compaction","reason":"auto","phase":"end","tokensBefore":165000,"tokensAfter":24100,"durationMs":9120,"summaryChars":3402,"firstKeptEntryId":"3f9a1c2e","usage":{"input":141000,"output":900,"cacheRead":0,"totalTokens":141900,"reasoning":0}}
{"type":"compaction","reason":"manual","phase":"end","tokensBefore":52000,"durationMs":1200,"error":"HTTP 500: …"}
```

`reason` 为 `auto` / `manual`；失败时 `end` 带 `error`。`run` 文本模式在 stderr 打印 `[compaction] auto: ~165000 -> ~24100 tokens`。日志：`auto compaction triggered`、`compaction started`、`context compacted`（info：tokens_before / tokens_after / summary_chars / duration_ms）、`compaction failed; continuing without compaction`（WARN）。相关 issue：`compaction_failed`（warn）、`tool_interrupted`（warn）、`session_persist_failed`（error，JSONL 写入失败）。

## LLM 重试与进度

OpenAI Responses / Chat Completions 与 Anthropic Messages 遇到**瞬时**故障时自动重试：连接 / 请求错误、读取响应体出错、流空闲超时、响应头超时（120 秒）、流提前结束（没有 `finish_reason` / `response.completed` / `message_stop`）、HTTP 408/429/5xx，以及流内的服务端故障：Anthropic 的 `overloaded_error` / `api_error` / `rate_limit_error`，OpenAI 的 `server_error` / `server_is_overloaded` / `rate_limit_exceeded` / `slow_down`。其它 4xx（400/401/403/404 …）和其它流内错误（额度用尽、请求无效等）从不重试；`probe-efforts` 的原样探测也不重试。是否重试只看状态码，错误响应体最多等 10 秒。
重试次数 `llmMaxRetries`：请求（`session.llmMaxRetries`，0..=20）> profile > 全局（默认 3 次额外尝试，0 禁用）。CLI：`run` / `ask` / `rpc` 的 `--llm-max-retries N`。退避从 1 秒指数增长，加 0–250ms jitter，上限 30 秒；服务端 `Retry-After`（秒或 HTTP-date，先限制到最多 60 秒）作为最短等待时间。abort 会立即取消请求或等待。

**已流出工具调用后也会重试（v0.10.6）**：工具只在整条助手消息成功结束（`Done`）后才执行，所以重放是安全的——被丢弃尝试里流出的文本、thinking（及其签名）、工具调用 delta 都不会执行、不会持久化，重试也不消耗回合（`maxTurns`），压缩检查（`before_call`）每次模型调用只做一次。以前只要发出过工具调用事件就不再重试，长时间推理后的断流会直接失败。

SSE / JSONL / RPC 消费者收到 `message_retry` 时必须丢弃当前未完成的助手消息（文本、thinking、工具调用），然后等待重放；最终历史只含成功的那次尝试：

```json
{"type":"message_retry","attempt":1,"maxRetries":3,"delayMs":1137,"kind":"idle_timeout","reason":"stream idle timeout after 1800s","discardedToolCalls":2}
```

- `attempt` 从 1 开始，`maxRetries` 是本次调用允许的重试次数；`delayMs` 是重放前的等待；`reason` 已脱敏。
- `kind`：`idle_timeout` | `stream_error` | `incomplete` | `headers_timeout` | `http_status` | `connect` | `overloaded` | `rate_limit` | `account_failover`（账号 failover 也用这个事件，`delayMs: 0`）。
- `discardedToolCalls`：被丢弃尝试里已经流出的工具调用数（从未执行）。
- 内置消费者都会重置：`/v1/chat` 非流式超时返回的部分文本只去掉被重试的那条消息，`sub-bot ask` 文本模式在终端里换行并在 stderr 提示 `[retry n/m] kind: reason; partial output above is discarded, replaying`，输出到管道 / 文件时按消息缓冲，stdout 里不会出现重复文本。

日志：每次重试一条 WARN（`provider`、`model`、`attempt`/`max_retries`、`kind`、`delay_ms`、`bytes_received`、`secs_since_last_byte`、`discarded_tool_calls`，会话 span 带 `session_id`；网络错误另带 `cause`，即已脱敏的底层错误链，例如连接是被重置还是保活超时）；重试后成功一条 INFO（`attempts`）；重试用尽一条 ERROR（同样带 `cause`）。每次重试产生 warn `llm_retry` issue（details：`attempt`、`maxRetries`、`kind`、`delayMs`、`discardedToolCalls`），最终失败仍产生 `llm_*` issue。

### 流空闲超时（streamIdleTimeoutSecs）

流空闲超时是“连续多久没有收到任何字节”就判定连接已死并按瞬时错误重试（推理模型思考时可能长时间不输出）。每收到一个字节重新计时。

- 取值 1..=7200（2 小时），默认 **1800** 秒（v0.10.6 之前是 300）。超出范围：配置加载报错并指出具体键路径（如 `providers.openai.accounts.work.streamIdleTimeoutSecs must be between 1 and 7200 (2 hours), got 0`）、HTTP 400、CLI 参数校验失败。
- 可设置位置与优先级：请求 `session.streamIdleTimeoutSecs` > `profiles.<name>.streamIdleTimeoutSecs` > `providers.<id>.accounts.<name>.streamIdleTimeoutSecs` > `providers.<id>.streamIdleTimeoutSecs` > 全局 `streamIdleTimeoutSecs`。账号 / provider / 全局决定 provider 实例的默认值（failover 到别的账号时用该账号自己的值）；profile / 请求级的值随每次请求发送，覆盖所有账号，也用于路由分类和压缩摘要调用。
- CLI：`run` / `ask` / `rpc` 的 `--stream-idle-timeout-secs N`（新会话）；`serve --stream-idle-timeout-secs N` 覆盖配置里的全局值。
- 请求级 `streamIdleTimeoutSecs` / `llmMaxRetries` 与 `maxTurns` 一样写进会话文件，恢复后的会话沿用创建时的值（`run --resume` / `rpc --resume` / `ask --session` 再传这两个参数会报错）。会话视图（`POST/GET /v1/sessions`）和 `GET /v1/profiles` 显示实际生效的 `streamIdleTimeoutSecs` / `llmMaxRetries`。
- 其它上限：LLM 流式请求本身没有总超时（只有 30 秒连接超时、120 秒等响应头和空闲超时）。profile 的 `runTimeoutSecs` 比空闲超时短时，创建会话记 WARN。`/v1/chat` 的 `chatTimeoutSecs`（默认仍为 900 秒）限制的是**整次运行**，同步和 `async:true` 都受它约束（`stream:true` 不受）；长时间的编码任务请在请求里传更大的 `timeoutSecs`（不设上限）或调大 `chatTimeoutSecs`。`sub-bot ask --timeout` 默认仍为 3600 秒，可按需加大。
- 连接保活与阻塞 I/O 超时：所有出站连接（LLM、MCP HTTP、工具、webhook、`ask`）开启 TCP keepalive（默认空闲 15 秒后每 15 秒探测一次，连续 5 次无应答共 90 秒，Linux `TCP_USER_TIMEOUT` 同步），可通过顶层配置 `tcpKeepaliveTimeoutSecs`（默认 `90`，`>= 1`）调整。阻塞文件系统操作（文件工具及会话/任务/用量/告警落盘）与 `grep`/`find` 搜索超时分别可通过顶层配置 `fsTimeoutSecs`（默认 `30`，`>= 1`）和 `searchTimeoutSecs`（默认 `300`，`>= 1`）调整。OpenAI 流内限流（`rate_limit_exceeded` / `slow_down`）与额度错误在重试用尽且未提交下游内容时会与 HTTP 429 一样触发多账号 failover。TLS ALPN 只协商 http/1.1，因此没有 HTTP/2 PING。

`task.progress` 不发送空白助手文本（工具执行进度仍保留）。Webhook 的 `Retry-After` 同时支持秒和 HTTP-date，过去日期按 0 秒处理，最长等待 60 秒。

## Install

### Homebrew

支持 macOS / Linux，arm64 / x86_64：

```bash
brew install dickwu/tap/sub-bot
```

示例配置安装在 `$(brew --prefix)/share/sub-bot/sub-bot.example.json`。

Formula 由 release workflow 自动更新；需要在本仓库配置 secret `HOMEBREW_TAP_TOKEN`，并授予它对 `dickwu/homebrew-tap` 的 push 权限。未配置时会跳过 tap 更新，不影响 Release 发布。也可以对本地 tap checkout 手动运行（版本号不带 `v`）：

```bash
scripts/update-tap.sh 0.4.0 /path/to/homebrew-tap
```

脚本下载 Release 的四个平台校验文件并生成 `Formula/sub-bot.rb`，不执行 commit 或 push。

### 手动安装 / 源码构建

从 [Releases](https://github.com/dickwu/sub-bot/releases) 下载对应平台的压缩包，并用 `.sha256` 校验：

| 平台 | 文件 |
|---|---|
| Linux x86_64 / arm64 | `sub-bot-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz` / `sub-bot-vX.Y.Z-aarch64-unknown-linux-musl.tar.gz` |
| macOS Intel / Apple Silicon | `sub-bot-vX.Y.Z-x86_64-apple-darwin.tar.gz` / `sub-bot-vX.Y.Z-aarch64-apple-darwin.tar.gz` |

解压后进入顶层目录，把 `sub-bot` 放到 PATH 里，并保留 `sub-bot.example.json` 作为配置模板。macOS 首次运行如果被拦截，执行 `xattr -d com.apple.quarantine sub-bot`。

从源码构建：`cargo build --release -p agentd`

## Local bots without tokens

本机 bot 可以通过 Unix domain socket 调用同一套 HTTP/SSE API，不必传 API token。Linux/macOS 的内核 peer credentials 提供 uid/gid/pid；`localClients` 将 uid 或用户名映射到已有 client，继续使用该 client 的 profile 权限和会话隔离。

将这些字段合并到现有配置（`dev-bot` 必须已在 `clients` 中定义；原有 `profiles` / `tokenSha256` 配置不变）：

```json
{
  "dataDir": "/home/peilin/.local/share/sub-bot",
  "unixSocket": "/home/peilin/.local/share/sub-bot/sub-bot.sock",
  "unixSocketMode": "0600",
  "localClients": [
    {"uid": 501, "client": "dev-bot"},
    {"username": "peilin", "client": "dev-bot"}
  ]
}
```

- `serve --unix-socket [<path>]` 开启 UDS；省略路径时用 `<dataDir>/sub-bot.sock`。`--data-dir` 覆盖配置 `dataDir`；没有覆盖时使用系统数据目录下的 `sub-bot`。路径不展开 `~`（CLI 可以用 shell 展开的 `~/...`），相对路径相对于进程工作目录。
- Linux 默认：`~/.local/share/sub-bot/sub-bot.sock`（遵循 XDG 数据目录）。macOS 默认：`~/Library/Application Support/sub-bot/sub-bot.sock`。
- TCP 默认仍是 `127.0.0.1:7878`，与 UDS 共用 router；`--bind none` 只启用 UDS。
- Socket 默认权限 `0600`；可设 `"unixSocketMode": "0660"` 供有权限的组使用（还要允许访问父目录，并管理好 socket 的组）。新建父目录默认 `0700`。启动只清理残留 socket，拒绝覆盖普通文件、符号链接或活动 listener；正常关闭时移除 socket。
- 每个 `localClients` 条目只能选择 `uid`、`username`、`"any": true` 之一，按配置顺序首个匹配生效。`{"any": true, "client": "dev-bot"}` 信任所有能访问 socket 的本地 uid。没有匹配时仍需 Bearer token。
- 可选 `"trustLoopback": {"client": "dev-bot"}`（默认关闭）允许 TCP loopback 无 token 请求，包括 `127.0.0.1`、`::1` 和 IPv4-mapped loopback。启用时启动日志会 WARN。**不信任 `X-Forwarded-For`**；代理连接按代理本身的 socket 地址判断，不能把不可信代理放在受信的 loopback 前面。
- **Authorization header 始终优先**：有效 Bearer token 覆盖本地身份；错误 token 或其他认证格式返回 401，不回退到本地信任。引用不存在的 client 会导致启动失败。

**安全取舍：任何以映射 uid 运行的进程，都能充当该 client；启用 `trustLoopback` 后，任何本地进程都能充当指定 client。** 这不是同一 uid 下不同 bot 的安全隔离。请保持 socket 和父目录权限严格，只映射可信用户；`any`/组共享会扩大信任范围。远程请求仍需要 token；不要把 loopback 信任当成反向代理后的远程认证。

```bash
# 使用配置中的身份映射；假定服务使用默认路径中的 JSON，同时监听 TCP 和默认 UDS
sub-bot serve --unix-socket
# 如使用不同位置的配置，显式指定；也可以只监听 UDS
sub-bot --config /path/to/sub-bot.json serve --unix-socket --bind none

curl --unix-socket ~/.local/share/sub-bot/sub-bot.sock http://localhost/v1/chat \
  -H 'Content-Type: application/json' -d '{"message":"请检查当前项目","session":{"profile":"coder"}}'
# macOS curl: --unix-socket "$HOME/Library/Application Support/sub-bot/sub-bot.sock"

sub-bot ask --profile coder --model gpt-6.2-sol "请检查当前项目"
sub-bot ask --json "逐事件输出 NDJSON"
sub-bot ask --profile coder --async --json "运行测试并总结"
printf '继续上次的任务' | sub-bot ask --session SESSION_ID -   # --resume 是 --session 的别名；服务重启后同样有效
sub-bot ask --socket /path/to/sub-bot.sock "hello"
sub-bot ask --url http://127.0.0.1:7878 --token-file /path/to/token "hello"
```

`ask` 和 `turns` 不启动 Hub 或 provider，不读取服务端密钥。连接优先级：显式 `--socket` 或 `--url`（二者互斥）> `<dataDir>/sub-bot.sock`（存在时）> `http://127.0.0.1:7878`。`dataDir` 来自 `--data-dir`、选中的配置文件或系统数据目录，按此顺序取值；自定义 socket 路径或 TCP 端口用 `--socket` / `--url`。认证用 `--token-file` 或 `SUB_BOT_TOKEN`（不从 `clients[].tokenSha256` 取 token），也可使用服务端已配置的本地身份映射。

`ask --model`（或 `SUB_BOT_MODEL`，命令行优先）仅在**新建会话**时向服务端发送 `session.model`，覆盖 profile 默认模型与 `--depth` / `--deep` 路由。服务端按该 profile 的 `allowedModels` 校验；不允许时，流式和异步模式都在 stderr 显示 HTTP 400 及服务端错误。未指定模型时由服务端决定，不使用本地配置中的默认模型。`--session` / `--resume` 沿用会话模型和账号；若同时指定了模型，CLI 会提示并继续原会话，`--effort` 仍可粘性修改。要更换模型，请新建会话。

默认同步请求使用 SSE，助手文本增量到达即写入并 flush stdout，结束时换行（工具事件不打印）。同步 `--json` 即时输出 NDJSON：第一行是从响应头 `x-session-id` 取得的 `{"type":"session","sessionId":"<id>"}`，可将该 ID 传给后续 `ask --session <id>` 继续会话（旧服务端未返回此头时省略该行）。随后逐行输出服务端事件，直到 `agent_settled`；如能读到会话视图，再附一行 `session_state`（含模型和推理强度等）。多行 SSE data 合并为单行 JSON。Unix socket 与 TCP 行为一致，纯文本 stdout 不变。`--async` 使用异步任务 API 并轮询到最终结果后打印最终文本，`--async --json` 仍打印完整最终 task 对象。HTTP/模型失败、abort 或流在 settled 前断开会向 stderr 报错并返回非零退出码，stdout 可能已包含部分输出。`--timeout <secs>`（默认 3600）限制从发出请求到取得最终结果的总等待时间，包括异步轮询和网络等待；超时不会自动取消服务端任务。

## 问题上报 (issues)

v0.5.0 将运行异常统一为 `IssueEvent`，写入日志目录下的 **`issues.log`（JSONL）**，并可投递到多个告警接收器。Webhook 沿用 v0.4 的 HMAC-SHA256 签名、独立 delivery ID、超时与重试；事件名为 **`issue`**，信封 `data` 是以下对象：

```json
{
  "id": "uuid", "ts": 1740000000000, "severity": "error",
  "kind": "tool_timeout", "component": "tool", "message": "operation timed out",
  "requestId": "optional", "client": "dev-bot", "sessionId": "optional",
  "taskId": "optional", "profile": "coder", "model": "optional", "tool": "bash",
  "details": {}, "count": 1
}
```

`ts` 为 Unix 毫秒；severity 为 `warn | error | fatal`。作用域字段和 `tool` 可省略。
运行侧来源（I2 接入）包括：LLM 错误、工具失败/超时、工具审批超时（`approval_timeout`）、run timeout / max_turns / token budget、abort、持久化 I/O、广播 lag、关闭时仍有在途工作、429 容量拒绝、调用方工具 callback 失败。核心还接入 webhook 最终投递失败、启动/配置失败、panic，以及本项目 crate 的 WARN/ERROR 日志（跳过 reporter/webhook 自身，防止循环）。

日志派生的 issue（`log_warn` / `log_error`）规则：已由结构化来源上报的事件，其日志带 `issue="typed"`，不再重复生成 `log_warn`。HTTP 访问日志 `request finished` 本身不是问题来源：4xx（调用方错误，原因已在响应里）带 `issue="none"`，从不上报——需要关注的 4xx 有自己的 issue，例如 401 的 `unauthorized request (missing or unknown bearer token)`、409 的 `session rehydration failed`、429 的 `session_limit`；5xx 带 `issue="fallback"`，只有当该请求里还没有更具体的 issue（例如 `session purge failed`、`list models failed`、504 的 `run_timeout`）时才作为 `log_error` 兜底上报。因此一个请求只产生一条 issue（`count: 1`），不会因为访问日志与具体日志共享去重键而变成 `count: 2`（v0.10.1 及以前的问题）。

### 配置

```json
{
  "alerts": {
    "webhookUrl": [
      "https://ops.example/alerts",
      {"url": "https://backup.example/alerts", "secretFile": "keys/backup", "minSeverity": "fatal"}
    ],
    "webhookSecretFile": "keys/alerts",
    "minSeverity": "error",
    "dedupWindowSecs": 60,
    "queueCapacity": 1000
  },
  "clients": [{
    "name": "dev-bot", "tokenSha256": "<sha256>", "profiles": ["coder"],
    "webhookSecretFile": "keys/client",
    "webhookUrl": [
      "https://bot.example/completed",
      {"url": "https://bot.example/events", "secretFile": "keys/events",
       "events": ["task.completed", "task.progress", "issues"], "minSeverity": "warn"}
    ]
  }]
}
```

- `webhookUrl` 保留单字符串兼容，也接受字符串/对象混合数组；每个列表最多 **10** 项，只允许无 URL 用户凭据的 HTTP/HTTPS 地址。
- `secretFile` 相对于配置文件目录，必须可读且非空；未指定则继承该 client/alerts 的 `webhookSecretFile`。密钥内容不进入 Debug。
- Client 条目省略 `events` 时只选 `task.completed`；必须显式列出 `issues` 才订阅问题，默认问题阈值 `warn`。订阅按 client + session/task 隔离。
- 全局 `alerts` 不受 client 作用域限制，忽略条目 `events`；默认阈值 `error`，条目 `minSeverity` 可覆盖。
- 请求 `callbackUrl` 的数组解析、任务订阅与 `GET /v1/issues` 由 I2 HTTP 接入；请求不能提供 `secretFile`，使用 client 默认 secret，所有 URL 必须匹配允许的 host。配置中的所有 webhook host 都隐式允许；请求 targets 替换该任务的默认 targets。

### CLI 与保证

```bash
sub-bot --config sub-bot.json issues test --severity error --message 'alert pipeline test'
sub-bot --config sub-bot.json issues tail -n 20
```

`issues test` 不需要初始化 LLM provider，向**所有** alert targets 发送一个 `test` 问题（诊断时忽略阈值），等待投递结果，只打印 host、state、attempts；任意失败退出非零。`issues tail` 打印 `issues.log` 最后 N 行。`--log-dir -` 禁用文件落盘，但不禁用告警。

- `report()` 不等待网络或文件 I/O；队列默认 1000，满时丢弃最旧项，随后输出带丢弃计数的 `issues_dropped`。内存保留最近 1000 个已处理问题。
- 同 `(kind, component, sessionId, client)` 在默认 60 秒窗口内首次立即发出，其余合并；窗口结束的摘要 `count = 被抑制次数 + 1`，**包含已经发出的首条，不应重复相加**。关闭 flush 会提前输出待发摘要。
- 各目标独立签名、delivery ID 和重试，最多 32 个网络投递并发；慢目标不阻塞其它目标/问题队列。失败生成 `webhook_delivery_failed`，仅去 alerts 和 JSONL，不回到订阅者；失败问题自身的投递不会递归生成问题。外部失败回调只有 host，保守排除同 host 的 alert targets；issue 内部失败可精确排除原 URL。
- 安全约定：来源不得传入 prompts/bodies/工具原文；details 递归剔除 prompt/content/body/text/messages/arguments/output 与密钥字段，掩盖 `sk-…`、像凭据的 `Bearer <值>`（至少 8 个字符且含数字或 `-._~+/=` 等符号，或长度 >= 20；`Authorization: Bearer|Basic|Token …` 整体掩盖）、JWT、GitHub tokens（`ghp_` / `gho_` / `ghu_` / `ghs_` / `ghr_` / `github_pat_`）、敏感赋值（`api_key` / `api key` / `token` / `secret` / `password` / `authorization` 后跟 `:` 或 `=`，含 JSON `"api_key":"…"`）以及已加载的 API key 与 webhook secrets；普通短语如 `missing or unknown bearer token`、`api key`、`token expired`、`Authorization header missing` 保持原样（v0.10.1 及以前 `bearer token` 会被误掩盖为 `[redacted]`）。message 最多 500 字符，details 超过 2 KiB 替换为 `{"truncated":true}`。不要将原始输入输出拼入自由文本 message；模式脱敏不能识别任意无标记的私密文本。
- JSONL I/O 失败只计数，不使服务失败；启动失败的同步告警最多等 5 秒，正常退出 flush 最多等 5 秒。panic 仅 best-effort 入队并调用原 hook；进程被强杀、超时退出或磁盘故障时不保证投递。问题不是持久化消息队列，接收端仍需按 delivery ID 幂等处理。

## 快速开始

```bash
sub-bot keys set --provider openai   # 推荐：无回显输入 key；macOS 存 Keychain，Linux 写 ~/.config/sub-bot/keys/openai-default.key（0600），无需改配置
# 或者自己管理 key 文件（600 权限），不进入环境变量，详见下文「API key」
mkdir -p ~/.config/sub-bot && install -m 600 /dev/null ~/.config/sub-bot/openai.key && $EDITOR ~/.config/sub-bot/openai.key
export OPENAI_API_KEY_FILE=~/.config/sub-bot/openai.key   # 或 --openai-key-file / 配置 apiKeyFile；也仍支持 OPENAI_API_KEY
sub-bot hash-token "$(openssl rand -hex 24)"   # 记下 token 原文给 bot，把输出的哈希填进配置
# XDG_CONFIG_HOME 未设或不是绝对路径时，macOS 和 Linux 都默认使用这个目录
mkdir -p ~/.config/sub-bot
cp -n sub-bot.example.json ~/.config/sub-bot/sub-bot.json   # 不覆盖已有文件；编辑 profiles / clients、路径及密钥来源
sub-bot serve --bind 127.0.0.1:7878 --unix-socket   # 自动读取默认路径；其它位置用 --config PATH
```

配置文件可把同一套 profile 提供给 `serve`、`run` 和 `rpc`。例如本地配置中有 `coder-openai` 时，可以直接运行 `sub-bot run --profile coder-openai "检查当前项目"`，不必绕经服务，也不用 Bearer token。它会在本进程加载所需的 provider 凭据（macOS 上可能需要 Keychain 授权）。`ask` 则连接已运行的服务，按服务端授权的 profile 工作。

**仅在使用内置配置时**，`serve` 才会提供单 client、单 `default` profile 模式，并自动将服务进程的有效 uid 映射到 client `default`。例如 `sub-bot --no-config serve --unix-socket` 启动后，同一用户可用 `sub-bot --no-config ask "hello"` 零 token 调用；同一 uid 的所有进程都获得该身份。TCP 仍需有效 token（内置模式下通过 `SUB_BOT_TOKEN` 或 `serve --token` 设置，省略则生成随机值，不打印）。**只要加载了文件**，无论自动发现还是显式传入，都用文件里的 `clients`、`localClients`、`trustLoopback`；没有隐式 uid 映射，`serve --token` 不覆盖文件中的认证配置。

试用时可加上 `--provider faux`，不调用 OpenAI。若要让 `serve` 也不联网更新估测价格，配置 `pricing.source: "builtin"`（见「用量统计」）。

**默认 OpenAI 模型**：自 v0.14.2 起默认是 `gpt-6.3-astra`。使用内置配置且 provider 为 OpenAI 时，内置 `default` profile 的 `allowedModels` 只包含 `gpt-6.3-astra`（`serve` / `run` / `rpc` 进程的 `--model` 显式指定的其它模型也会加入自己的内置列表）。用 `ask --model` 不会扩大服务端的列表。配置文件中可自行设置 `allowedModels`，不填则不限制。

`serve` 收到 Ctrl-C 或 SIGTERM 时停止接受新会话/提交，取消正在运行的会话，等运行收尾并写入 JSONL 后退出。

## 按请求选择工作目录

工作目录 `cwd` 在**创建会话时**选定：文件工具以它为相对路径基准，`bash` 从那里启动。另有一个 `sessionRoot`，只用于限制向上读取项目指令。两者都是解析符号链接后的绝对路径，由会话固定，不能用 PATCH 更改。

`workspaceRoots` 仍是必填的非空列表。第一个存在且可用的目录是默认 cwd；相对 `workspaceRoots` 以 sub-bot **进程启动目录**为基准，不是配置文件目录。同一配置供不同启动目录下的 `serve` 和 `run` 共用时，建议配置绝对根。`--workspace`（默认 `.`）只填入内置 `default` profile 的 `workspaceRoots`，不会覆盖自动发现或显式指定的文件；它也不同于每个会话的 `--cwd`。

| profile 的 `allowedWorkspaceRoots` | 可选的 cwd（先解析符号链接，再按路径组件判断） |
|---|---|
| 省略或 `["*"]` | 任意现有目录（默认） |
| `[]` | 仅 `workspaceRoots` 本身及其子目录，恢复 v0.13 的选择限制 |
| `["/Volumes/Builds"]` | `workspaceRoots` 和列出的额外目录本身及其子目录 |

旧配置不用改也能读取，**但外部 cwd 不再默认拒绝**。额外目录必须是绝对路径，不能混用 `"*"`，也不接受裸字符串、`null` 或部分通配。尚未挂载或不是目录的根不授予权限，也不会导致服务无法启动。默认或 HTTP 相对请求需要一个可用的默认目录；绝对请求可以在默认目录不可用时直接通过策略检查。不会创建目录，也不会展开路径里的 `~` 或 `$HOME`（shell 可在传参前展开）。

- **本地**：`run --cwd`、`rpc --cwd` 以及 JSONL `prompt.cwd` 都以启动 sub-bot 的进程目录为相对路径基准。没有 `--workspace-root` 或 `workspaceRoot` 别名。
- **HTTP**：`POST /v1/sessions` 接受 `cwd`；`POST /v1/chat` 接受 `cwd` 或 `session.cwd`。相对路径以该会话 profile 的默认目录为基准，不是调用方的路径。两处都填时，若解析出的输入路径不同，直接返回 400，不到磁盘上比较指向。
- **续聊**：`run` / `rpc --resume` 或 HTTP `sessionId` 沿用记录的 `cwd` / `sessionRoot`。可用 `--cwd`、chat 的 `cwd` 或 `/v1/sessions/{id}/prompt` 的 `cwd` 断言目录；解析后必须与原目录相同，否则返回冲突（HTTP 409）。HTTP 断言使用会话自己的 profile；不能靠传另一个 profile 改变基准。`ask --cwd <dir>` 会把目录作为 `session.cwd` 发给服务端（相对路径先按 ask 进程目录转成绝对路径）；配合 `--session` 时同样只作断言。

```bash
sub-bot run --cwd "$HOME/src/app" "检查项目结构"
sub-bot ask --socket "$SOCK" --profile coder --cwd /Volumes/GWD/inter "列出顶层文件"
sub-bot rpc --cwd "$HOME/src/app"              # 启动时绑定；或不加参数，在首条 prompt 中给 cwd
sub-bot profiles --json                       # 只读本地配置，不连服务、不读密钥、不探测挂载
sub-bot --no-config --workspace "$HOME/src" run "检查默认目录"  # 强制使用内置 default profile
```

无 `--cwd` 且不恢复的 RPC，可用这条 JSONL 作为第一条会话命令：

```json
{"id":"1","type":"prompt","message":"检查项目结构","cwd":"../app"}
```

HTTP 示例（`$BOT_TOKEN`、`$SID` 分别代表调用 token 和已有会话 ID）：

```bash
curl -s localhost:7878/v1/sessions -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"profile":"coder","cwd":"app"}'
curl -s localhost:7878/v1/chat -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"检查项目结构","session":{"profile":"coder","cwd":"app"}}'
curl -s localhost:7878/v1/chat -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"检查构建目录","profile":"coder","cwd":"/Volumes/Builds/job","model":"gpt-6.2-sol"}'
curl -s "localhost:7878/v1/sessions/$SID/prompt" -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"继续","cwd":"app"}'
```

当 `cwd` 在 `workspaceRoots` 内时，`sessionRoot` 取配置顺序中第一个匹配的根；其它目录（含额外允许树中的子目录）以 `cwd` 自身为 `sessionRoot`，不找 Git 根，不读取上级项目指令。每层只选第一个存在的文件：`AGENTS.override.md` > `AGENTS.md` > `CLAUDE.md`；注入可读文本时从 `sessionRoot` 到 `cwd` 排列，越近的越靠后。`loadContextFiles: false` 完全禁用。

`GET /v1/profiles` 只列该 client 可用的 profile；例如其中一项（省略其它字段）：`{"name":"coder","workspaceRoots":["./work"],"allowedWorkspaceRoots":["*"]}`。本地 `profiles --json` 使用相同字段，但列出本地配置中的全部 profile。两者都不探测路径。

**这不是文件访问控制。** 策略只约束可选的会话目录和项目指令的向上查找；文件工具的相对路径检查不阻止 OS 跟随符号链接，而 `bash` 能访问服务用户有权限的路径。只把有这些工具的 profile 授权给可信调用方。

## 配置（`sub-bot.json`）

macOS 和 Linux 的查找顺序相同：

1. 显式 `--config <PATH>`；
2. `SUB_BOT_CONFIG`；
3. 一个默认路径：`$XDG_CONFIG_HOME/sub-bot/sub-bot.json`（仅当 `XDG_CONFIG_HOME` 是绝对路径），否则是 `~/.config/sub-bot/sub-bot.json`（优先绝对的 `HOME`，否则用系统记录的 home）。不搜索当前目录；如果选了 XDG 路径但文件不存在，不再查 `~/.config`；
4. 仅当没有指定文件且默认文件不存在（或无法确定默认路径）时，使用内置 `default` profile。

这是从**磁盘**读取配置，不读取运行中服务的配置状态。如果终端里的 XDG 路径和 LaunchAgent 固定的 `--config` 不同，请给 CLI 传入同一绝对路径。显式或环境变量指定的文件必须存在；选中的文件若不可读、不是普通文件、是悬空链接、JSON 损坏或未通过当前命令的校验，报错退出，不回退。日志 `configuration selected` 在 stderr 标明 `config_source`（`explicit` / `env` / `default-path` / `built-in`）及路径或回退原因，不影响 stdout 的 JSON / RPC 输出。`ask` / `turns` / `usage` / `pricing` 经常被脚本调用，这条日志是 DEBUG（用 `--log-level debug` 查看；设置了 `RUST_LOG` 时以它为准），其它命令是 INFO。

`--no-config` 跳过 `SUB_BOT_CONFIG` 和默认路径，强制使用内置配置；不能与显式 `--config` 同用。它不会禁用模型、key、token 等其它环境变量，也不会隔离存储目录。`hash-token`、`keys set` / `keys delete`、`--help` / `--version` 不读取配置，可在文件损坏时用于诊断和修复。

轻量命令只解析其所需的字段：`ask` / `turns` 读 `dataDir`，`profiles` 读 profile 与工作目录策略，`usage` / `pricing` 读目录和价格设置，`keys list` / `keys reauth` 读 key 相关设置。它们仍会检查 JSON 语法和所读字段，不加载其它服务端设置或引用的 webhook 密钥。`keys check` 使用完整配置检查凭据；`usage` / `pricing` 的公开价格刷新规则不变。

```jsonc
{
  "defaultModel": "gpt-6.3-astra",           // 默认 gpt-6.3-astra
  "sessionIdleTtlSecs": 3600,                 // 普通会话空闲 TTL，0 禁用
  "chatSessionTtlSecs": 600,                  // /v1/chat 自动创建会话的空闲 TTL，0 禁用（独立于普通 TTL）
  "maxSessionsPerClient": 64,                // 每个 client 的内存会话上限，0 不限制
  "sessionDir": null,                         // 会话 JSONL 目录（按 client 分子目录），默认 <dataDir>/sessions
  "persistSessions": true,                    // false 关闭会话持久化（serve / run / rpc），见「会话持久化与恢复」
  "compaction": {                             // 上下文压缩默认值，profile 的 compaction 逐字段覆盖，见「上下文压缩」
    "enabled": true, "thresholdPct": 80, "keepRecentTokens": 20000, "model": null, "maxSummaryTokens": 4000
  },
  "taskTtlSecs": 3600,                       // 已完成任务保留秒数（从完成时计时）；0 在下次清理时过期
  "webhookMaxAttempts": 6,                   // webhook 最大投递次数（含首次）
  "defaultReasoningEffort": "high",           // 可选：全局默认推理强度
  "defaultApi": "auto",                       // 可选：auto|chat|responses，默认 auto
  "streamIdleTimeoutSecs": 1800,              // LLM 流连续无字节的超时（1..=7200，默认 1800）；provider / 账号 / profile / 请求可覆盖
  "chatTimeoutSecs": 900,                     // /v1/chat 非流式默认等待上限
  "keychainTimeoutSecs": 30,                  // 每次 macOS Keychain 读取的等待上限（>= 1），见「Keychain 读取超时」
  "apiKeyFile": "/etc/sub-bot/openai.key",    // 可选：OpenAI key 文件，相对路径相对配置文件目录
  "toolApproval": "never",                    // 可选：未设置 toolApproval 的 profile 使用的工具审批策略，默认 never，见「工具调用审批」
  "mcpServers": {                             // 可选：MCP 服务器定义（stdio command 或 HTTP url），profile 通过 mcpServers 引用，见「MCP 服务器」
    "fs": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/code"]}
  },
  "profiles": {
    "coder": {
      "workspaceRoots": ["/home/me/code"],     // 第一个可用目录是默认 cwd；匹配的 workspace 决定项目上下文边界
      "allowedWorkspaceRoots": ["*"],          // 可选，默认 ["*"]；[] 仅 workspaceRoots，或填额外允许的绝对目录
      "tools": ["read", "ls", "grep", "find", "edit", "write", "bash"],  // 白名单，默认就是这些；也可写 "preset:readonly" / "preset:no-shell"（见「内置工具与预设」）
      "model": "gpt-6.3-astra",                // profile 默认模型
      "allowedModels": ["gpt-6.3-astra"],  // 可选：支持 * 通配，不填则不限制
      "reasoningEffort": "high",               // 可选：none|minimal|low|medium|high|xhigh|max 或 provider 小写名称
      "api": "auto",                           // 可选：auto|chat|responses，覆盖 defaultApi
      "maxOutputTokens": 8000,                 // 可选：单次模型调用的输出上限
      "tokenBudget": 300000,                   // 可选：整次运行的 token 预算，用完后禁止再调工具、要求直接给结论
      "runTimeoutSecs": null,                 // 可选：整次运行的秒数上限，默认不限时；超时等同 abort
      "streamIdleTimeoutSecs": 3600,           // 可选：本 profile 的流空闲超时（1..=7200），优先于账号 / provider / 全局，见「流空闲超时」
      "llmMaxRetries": 3,                      // 可选：瞬时 LLM 错误重试次数（覆盖全局，0 禁用）
      "systemPrompt": null,                    // 替换默认编码前言
      "appendSystemPrompt": "...",             // 追加内容
      "loadContextFiles": true,                // 从 sessionRoot 到 cwd 注入项目指令（含两端）
      "allowSystemPromptOverride": false,      // 是否允许 bot 在请求里覆盖或追加系统提示
      "allowCallerTools": false,               // 是否允许 bot 注册回调工具
      "toolApproval": "never",                 // 可选：never（默认）| always | {default, tools, bash, timeoutSecs, onTimeout}，见「工具调用审批」
      "mcpServers": ["fs"],                    // 可选：MCP 服务器（全局名字 / {name, tools} 收窄 / 内联定义）；不填 = 没有 MCP 工具
      "maxTurns": 150,                         // 可选：单次 run 的模型调用上限（回合预算，>= 1，默认 150，没有封顶）；见「回合预算（maxTurns）」
      "onMaxTurns": "stop",                    // 可选：达到上限时 stop（默认）| ask（暂停等调用方延长）| summarize（再给一次不带工具的总结调用）
      "maxTurnsAskTimeoutSecs": 600,           // 可选：onMaxTurns=ask 时等待调用方的秒数（>= 1，默认 600），超时停止
      "contextWindow": null,                   // 可选：覆盖模型上下文窗口（token，>= 1000），用于自动压缩阈值
      "compaction": {"thresholdPct": 70},      // 可选：覆盖全局 compaction 的部分字段
      "deepModel": "claude-fable-5-1",         // 可选：depth=deep 用的模型；anthropic profile 默认固定为 claude-fable-5-1；"latest:claude-fable" 跟随最新版
      "autoRoute": false,                      // 可选：true 时默认 depth=auto（第一次 prompt 前用 routerModel 分类）
      "routerModel": null,                     // 可选：分类用的模型，默认 = profile 基础模型
      "shellEnv": {                            // 可选：bash 子进程的环境变量策略
        "mode": "inherit",                     // inherit（默认，继承后剔除）| allowlist（清空后只保留基础变量和 allow）
        "deny": ["AWS_*", "GITHUB_TOKEN"],     // 额外剔除，支持 * 通配
        "allow": []                            // inherit 下豁免 deny；allowlist 下额外保留
      }
    }
  },
  "clients": [
    {
      "name": "dev-bot", "tokenSha256": "<sub-bot hash-token 的输出>", "profiles": ["coder"],
      "webhookUrl": "https://bot.example/hooks/sub-bot", // 可选：默认结果投递地址，只允许 http/https
      "webhookSecretFile": "keys/webhook.key",          // 可选：HMAC key；相对配置文件目录，加载时读取并 trim
      "webhookAllowedHosts": ["other.example", "localhost:8080"] // 可选：允许请求覆盖的目标 host 或 host:port
    }
  ]
}
```

- **`sub-bot.example.json` 里的 `tokenSha256` 是占位符，必须替换**。配置里只存 token 的 SHA-256，不存原文；加载时要求恰好 64 个十六进制字符，并拒绝未知 profile 引用、空 `workspaceRoots`、未知工具或预设。
- 全局参数（也可以用环境变量设置）：
  - `--config <PATH>`（`SUB_BOT_CONFIG`）和 `--no-config`：选择配置来源，见上文
  - `--workspace <DIR>`：只设置内置 `default` profile 的工作目录
  - `--data-dir <PATH>`：覆盖配置 `dataDir`
  - `--provider openai|anthropic|faux`
  - `--model`（`SUB_BOT_MODEL`）：`serve` 时覆盖全局默认模型（profile 或 provider 的默认值仍可优先）；`rpc` / `run` / `ask` 时为新会话指定模型，受 profile 的 `allowedModels` 限制
  - `--reasoning-effort` / `--effort`（`SUB_BOT_REASONING_EFFORT`）：同上，取值 `none|minimal|low|medium|high|xhigh|max` 或 provider 小写名称；`ask` 时作为 `/v1/chat` 顶层 `reasoningEffort` 发送（粘性）
  - `--api`（`SUB_BOT_API`）：`auto|chat|responses`，`serve` 时覆盖 `defaultApi`，`rpc` / `run` 时指定本会话
  - `--session-dir`（`SUB_BOT_SESSION_DIR`）：会话 JSONL 的持久化目录，按 bot 分子目录存放；优先于配置 `sessionDir`，默认 `<dataDir>/sessions`
  - `--no-persist-sessions`：不持久化会话（同 `persistSessions: false`），优先于 `--session-dir` / `SUB_BOT_SESSION_DIR`
  - `--openai-key-file`：从文件读取 OpenAI API key（见「API key」）
  - `--keychain-timeout-secs`（`SUB_BOT_KEYCHAIN_TIMEOUT_SECS`）：覆盖 `keychainTimeoutSecs`（>= 1），对 `serve` / `run` / `rpc` / `keys check` / `keys list` 等所有读取 Keychain 的命令生效
  - `--log-level`、`--log-dir`、`--log-format`

**升级提醒**：已 `export` 的 `SUB_BOT_MODEL` 现在也会影响新建的 `ask` 会话，即使连到另一台服务。要让 `ask` 使用服务端默认值，可执行 `unset SUB_BOT_MODEL`，或只对启动服务的命令设置（如 `SUB_BOT_MODEL=gpt-6.2-sol sub-bot serve`）。

## 模型与推理强度

```bash
sub-bot models                       # 合并已加载 provider 的模型；OpenAI 默认去掉非对话模型和日期快照；行首 * = 被 profile 的 allowedModels 允许
sub-bot models --all --json          # 全部模型，JSON 输出
sub-bot --config sub-bot.json models --profile coder   # 只列 coder 的 allowedModels 允许的
sub-bot --model gpt-6.1-sol --reasoning-effort high run "解释一下这个仓库的结构"
sub-bot --model gpt-6-astra --reasoning-effort xhigh run --json "say hi"
```

`models` 显示 provider、模型 id、完整推理档位和 `default`；方括号标出允许的最高三档，例如 `low,medium,[high,xhigh,max] default=medium`。`-` 表示不支持，`?` 表示未知。JSON 保留完整 `reasoningEfforts`，新增 `allowedEfforts` 和 `defaultEffort`。

不带 `--profile` 时，若已加载配置中 OpenAI 相关 profile 设置了 `allowedModels`，文本输出在被任一 profile 允许的模型行首标 `*`（stderr 摘要注明 `* = allowed by profiles`，`--all` 同样标记）；`--json` 每个模型带布尔字段 `allowed`（任一 profile 允许即 true；没有任何 profile 限制时都为 true）。`--profile` 仍只列该 profile 允许的模型。

- 名称支持 `none`（别名 `off`，内置名称大小写不敏感）、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`，以及 `[a-z0-9_-]{1,32}` 的未来 provider 名称（如 `ultra`）。未知名称不假定全局排序，只采用 provider 列表的顺序。
- 模型优先级：请求/命令行 > profile > `defaultModel`；`allowedModels` 仍是模型白名单。
- 强度优先级：请求/命令行 > profile > `defaultReasoningEffort`；均未设置则不发 effort/thinking，让 provider 使用默认值（目录中的 default 仅作说明，不自动填入）。
- **最高三档规则**：已知模型只允许完整目录中最高的三档，`none`/`minimal` 也计为档位。不足三档则全部允许。低于范围向上钳制；缺失/超高的内置名称取最近允许档位，平局取高；不在目录里的未知名称取最高档并标记 `unknown level`。例如 gpt-5 的 minimal → low，gpt-6-astra 的 low → high，sonnet-4-6 的 xhigh → max。所有调整记 warn；不支持的模型省略参数。
- 表外模型原样发送。OpenAI 400 的 `Supported values are: ...` 保留原始顺序和未知名称，缓存按（模型、API、是否带工具）区分；内置名称按列表中已知档位取最近（平局取高），无法定位的名称（如未列出的 `ultra`）取列表最高档重试，最多两次。
- Anthropic 4.7+/已列出的 5.x 用 `thinking: adaptive` + `output_config.effort`（low/medium/high/xhigh/max）；opus/sonnet-4-6、mythos-preview 同机制但没有 xhigh。opus-4-5 用 effort + enabled budget；sonnet/haiku-4-5 仅 enabled budget（low/medium/high → 8192/16384/32000），不发 effort。日期后缀不影响目录匹配。未知 Claude 用 adaptive + effort 原样传递。
- Adaptive 默认输出额度按**有效**档位为 low/medium 16000、high 32000、xhigh 64000、max 为模型上限；显式 `maxOutputTokens` 优先，最终不超过模型上限（已知 adaptive 128000、4.5/未知 64000）。Budget 机制还保证输出额度至少 budget+4096。启用 thinking 不发 temperature；签名 thinking 回放保持不变。

### 推理能力表（不经过钳制）

主要来自 2026-11-02 的 `probe-efforts` 实测（none…max + ultra）；GPT-6.2 两项为内置目录能力。GPT-6.2 Sol 的目录默认档位是 `medium`，Astra 未指定；默认值仅供显示，不自动发送。

| 模型 | 接受的档位 | 最高三档 |
|---|---|---|
| gpt-5 / 5-mini / 5-nano | minimal, low, medium, high | low, medium, high |
| gpt-5.1 | none, low, medium, high | low, medium, high |
| gpt-5.2 / 5.4 / 5.4-mini / 5.4-nano / 5.5 | none … xhigh | medium, high, xhigh |
| gpt-5.6-luna/sol/terra, gpt-6-luna/sol, gpt-6.1-terra | none, low … max | high, xhigh, max |
| gpt-6-astra, gpt-6.1-sol | low … max | high, xhigh, max |
| gpt-6.2-astra, gpt-6.2-sol | low, medium, high, xhigh, max | high, xhigh, max |
| gpt-6.3-astra | low, medium, high, xhigh, max | high, xhigh, max（`default=xhigh`） |
| o3 | low, medium, high | low, medium, high |
| chat-latest | medium | medium |
| gpt-4.x / 3.5 | 不支持 reasoning_effort | - |
| claude fable-5/5-1, opus-4-7/4-8/5/5-5, sonnet-5/5-5, haiku-5-5 | low … max | high, xhigh, max |
| claude opus-4-6, sonnet-4-6 | low, medium, high, max | medium, high, max |
| claude opus-4-5 | low, medium, high（effort + budget） | low, medium, high |
| claude haiku-4-5 | 不支持 effort（仅 budget） | low, medium, high（映射为 budget） |

`ultra` 两家 API 都不接受：OpenAI 返回 `Supported values are: 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', and 'max'`，Anthropic 返回 `Input should be 'low', 'medium', 'high', 'xhigh' or 'max'`。`max` 在两家都高于 `xhigh`。


```bash
sub-bot probe-efforts --model gpt-6-astra --api responses --openai-key-file keys/openai.key
sub-bot --config sub-bot.json probe-efforts --model claude-sonnet-5-5 --provider anthropic --levels high,xhigh,max,ultra --json
sub-bot probe-efforts --model claude-opus-4-5 --thinking enabled --anthropic-key-file keys/anthropic.key
```

默认探测 `none,minimal,low,medium,high,xhigh,max,ultra`。每档一次无工具的 `Reply with OK`，绕过目录、运行时降级/缓存和瞬态重试。OpenAI 输出上限 none 为 256，其它档位 1024；Anthropic 为 2048。Anthropic 默认 adaptive；若 HTTP 400 指向 thinking 字段，再试一次 omit。显式 `--thinking adaptive|omit|enabled` 固定变体，不自动回退。沿用正常 key-file/config/base URL 解析，仅加载选定 provider。每档一行，或 `--json` 数组 `{model,provider,level,accepted,status,variant,error,supportedValues}`；错误先脱敏再截取 300 字符，未取得 HTTP 状态时为 null。探测失败也会继续后续档位；这是能力诊断，不是质量评估。运行时修改 effort 见下文「动态推理强度与模型路由」。

## 动态推理强度与模型路由（v0.8.0）

### 动态推理强度

**gpt-6.3-astra 的默认推理强度**：新建会话使用 `gpt-6.3-astra` 且调用方没有显式指定 `--effort` / `reasoningEffort` 时，使用 `xhigh`，优先于 profile 的 `reasoningEffort` 和全局 `defaultReasoningEffort`；显式指定的 effort 仍然生效。恢复的会话沿用保存的值。

每个会话保存一个**请求的**推理强度（`requestedReasoningEffort`）和按当前模型解析后的**实际**值（`reasoningEffort`）。所有修改都经过 `agent_ai::models::resolve_effort`（已知模型只允许目录中最高三档，超出时钳制并记 warn，原因写在 `effortAdjusted`）。修改是**粘性的**：从这条消息起一直生效，并且从**下一次模型调用**开始生效——运行中修改也一样（例如当前工具调用结束后的那次调用）。名称语法非法返回 400。

```bash
# 新建会话时指定
curl -X POST localhost:7878/v1/sessions -H "Authorization: Bearer $T" -d '{"profile":"claude","reasoningEffort":"high"}'
# 会话中途修改（运行中也可以），返回 200 + 会话视图
curl -X PATCH localhost:7878/v1/sessions/$SID -H "Authorization: Bearer $T" -d '{"reasoningEffort":"max"}'
# 随消息修改（粘性）
curl -X POST localhost:7878/v1/sessions/$SID/prompt -H "Authorization: Bearer $T" -d '{"message":"继续","reasoningEffort":"xhigh"}'
# /v1/chat 顶层字段：作用于新会话或 sessionId 指定的已有会话
curl -X POST localhost:7878/v1/chat -H "Authorization: Bearer $T" -d '{"message":"hi","sessionId":"'$SID'","reasoningEffort":"high"}'
# CLI：--effort 是 --reasoning-effort 的别名
sub-bot ask --effort high "解释这个仓库"
# RPC
{"id":"7","type":"set_reasoning_effort","level":"low"}
← {"id":"7","type":"response","command":"set_reasoning_effort","success":true,"data":{"requested":"low","effective":"medium","adjusted":"clamped to allowed top-three levels","allowedEfforts":["medium","high","max"]}}
```

每次修改在事件流上广播 `{"type":"effort_changed","requested":..,"effective":..,"adjusted":..}`，并记 `reasoning effort changed` info 日志（session_id / requested / effective）。

### Claude 模型路由（depth）

- **默认模型**：provider 为 anthropic 且请求和 profile 都没有指定模型时使用 `claude-opus-5-6`（v0.14.4 起）；`providers.anthropic.defaultModel` 可覆盖，profile `model` 再覆盖它（全局 `defaultModel` 本身是 `claude-*` 时也视为已配置）。
- **profile 字段**：`deepModel`（anthropic profile 默认**固定**为 `claude-fable-5-1`，不会自动跟随新版本）、`autoRoute`（默认 false）、`routerModel`（默认 = profile 基础模型）。想跟随最新版可写 `"deepModel": "latest:claude-fable"`：在 provider 模型目录（Hub 缓存，最多每 10 分钟刷新）中取该前缀下版本号最新的 id（`claude-fable-5-1` > `claude-fable-5`；同版本存在无日期 id 时忽略 `-20260101` 这类快照），记 `deep model alias resolved` 日志；解析失败时使用基础模型并在 `routing.reason` 中说明原因。
- **depth**：`standard`（基础模型）| `deep`（deepModel）| `auto`（分类器决定）。默认 `autoRoute ? auto : standard`。可在 `POST /v1/sessions`、`/v1/chat`（顶层或 `session` 内）、首个 prompt 之前的 `PATCH /v1/sessions/{id}`、`POST .../prompt`（仅首个）、`ask --deep` / `ask --depth <d>`、`rpc --depth <d>` / `run --depth <d>`、RPC `prompt` 的 `depth`（仅首个）中指定。路由在创建会话或**第一次 prompt** 时决定，之后**不会重新路由**；首个 prompt 之后再给 depth 返回 409（RPC 返回 `success:false`）。
- **优先级**：调用方显式 `model` 总是胜出（depth 被忽略，reason `explicit model`）> depth。
- **auto 分类器**：第一次 prompt 前用 routerModel 做一次便宜调用（允许时用 low 推理强度、否则不发；最多 200 输出 token、无工具、30 秒超时），固定系统提示要求只回答 `{"deep":true|false,"reason":"<=20 words"}`；回复中查找 JSON 对象。出错/超时/无法解析时使用 standard，reason 为 `router error: ...`，并上报 warn 级 issue `routing_error`。分类调用的用量单独记录在 `routing.usage`，并计入 `run --json` 的 `totalUsage`。没有配置 deepModel 时不调用分类器。
- 选定模型后按该模型的能力重新解析推理强度（例如 profile `medium` 在 fable 上会被钳制到 `high`），并广播 `{"type":"model_routed","routing":{...}}` 事件、记 `model routed` 日志（session_id / depth / model / reason）。

### 报告字段

会话视图（`POST/GET/PATCH /v1/sessions[/{id}]`）、`/v1/chat` 响应、task `result`、`run --json`、`ask --json`（最后一行 `{"type":"session_state",...}`）和 RPC `get_state` 都包含：

```json
{
  "model": "claude-fable-5-1",
  "reasoningEffort": "high",
  "requestedReasoningEffort": "medium",
  "effortAdjusted": "clamped to allowed top-three levels",
  "allowedEfforts": ["high", "xhigh", "max"],
  "routing": {"depth": "auto", "model": "claude-fable-5-1", "baseModel": "claude-opus-5-5", "deepModel": "claude-fable-5-1",
              "auto": true, "reason": "router: open-ended design task", "usage": {"input": 120, "output": 18, "...": 0}, "decided": true}
}
```

`/v1/models` 与 `sub-bot models --json` 的每个模型带 `allowedEfforts`（最高三档）和 `defaultEffort`；`/v1/profiles` 返回每个 profile 的 `reasoningEffort`、`allowedEfforts`、`defaultEffort` 和 `routing: {deepModel, autoRoute, routerModel, defaultDepth}`。

### 用哪个 API（`api`）

- `auto`（默认）：gpt-5.4 及以后、gpt-6.x、o 系列走 **Responses API**（`POST /v1/responses`，流式 SSE，`function_call` / `function_call_output`，`reasoning.effort`，usage 含 reasoning tokens），其它模型走 Chat Completions
- 优先级：请求/命令行的 `api` > profile 的 `api` > `defaultApi`
- 2026-10 实测：gpt-5.4 及以后在 Chat Completions 上不允许“函数工具 + reasoning_effort”，gpt-6.x 在 Chat Completions 上带工具完全不可用。`auto` 下遇到这种错误会自动切到 Responses 并记住；显式 `api: "chat"` 时只会去掉 reasoning_effort 重试一次（记 warn），仍然失败就直接报错并提示改用 `responses`
- `run --json` 输出 `sessionId`、`persisted`、`resumed`、`api`、`reasoningEffort`（**实际生效**的值）、`requestedReasoningEffort`（请求的值）、`usage`（最后一次调用）和 `totalUsage`（整次运行累计，含 `reasoning`、路由分类与压缩摘要调用）
- 日志里 `llm` span 的 `api` / `reasoning_effort` 是实际发送的值（`-` 表示未发送）

## 日志

- 级别：`--log-level info`（或 `SUB_BOT_LOG`）；`RUST_LOG=agentd=debug,agent_ai=trace` 可以按模块细调
- stderr 输出人类可读格式；文件日志按天滚动（`sub-bot.YYYY-MM-DD.log`，保留 14 天），默认为 JSON 格式（`--log-format text` 可改）
- 默认目录（`--log-dir <dir>` 可改，`--log-dir -` 关闭文件日志）：
  - Linux：`~/.local/share/sub-bot/logs`
  - macOS：`~/Library/Application Support/sub-bot/logs`
- 每行日志都带 span：`request_id`（沿用请求的 `X-Request-Id`，也会回写到响应头）/ `bot` / `session_id` / `profile` / `model` / `reasoning_effort` / `tool`
  - `session created`（INFO）：记录规范化的 `cwd` / `session_root`、`cwd_policy`（`any` / `list`）、`cwd_decision`（`workspace_root` / `allowed_workspace_root` / `any`）以及 `restored`。路径在日志中脱敏、转义控制字符；拒绝时 DEBUG 只记录 profile、策略和决定，不记录被拒绝的路径。
  - `session_run` span：`requested_reasoning_effort` 是请求值，`reasoning_effort` 是按（路由后）实际模型解析的值；`model` / `reasoning_effort` 每个 span 只记录一次（text 格式不再出现重复字段）
  - `grep` / `find` 工具在 debug 级各有一个 span（正则只记长度，不记原文；记录 root、glob、type 与各选项），结束时 debug 记录搜索文件数、匹配数、耗时和是否截断；无法读取的路径汇总为一条 warn（`search skipped unreadable paths`，不作为 issue 上报）
- 不会记录 API key、bot token 或回调 token；提示词、输出和文件内容只记录长度

## 其它 bot 如何调用

### HTTP + SSE

所有 `/v1/*` 接口（除 `/v1/health` 外）都需要认证：默认是 `Authorization: Bearer <bot token>`，也可以显式配置上面的 UDS uid 映射或 loopback 信任。

| 方法和路径 | 说明 |
|---|---|
| `GET /v1/health` | 健康检查（无需鉴权） |
| `GET /v1/profiles` | 当前 bot 可用的 profile（含 `model`、`allowedModels`、`reasoningEffort`、`allowedEfforts`、`defaultEffort`、`routing`；`tools` 含当前可用的 MCP 工具名，另有 `mcpServers`；包含 `workspaceRoots` 与 `allowedWorkspaceRoots`（只显示已配置的值，默认策略显示 `["*"]`）） |
| `GET /v1/mcp` | 当前 bot 的 profile 引用的 MCP 服务器：`{servers: [{name, transport, status, required, serverName, serverVersion, connectMs, connectedAt, restarts, lastError, toolCount, tools: [{name, mcpName, description}]}], profiles: {<profile>: [server…]}}`，见「MCP 服务器」 |
| `GET /v1/models?profile=&all=&provider=` | 实时模型列表（按 provider 缓存 10 分钟），每项带 `provider` / `reasoning` / `reasoningEfforts` / `allowedEfforts` / `defaultEffort`；`profile` 只返回该 profile 允许的 |
| `GET /v1/sessions?limit=` | 列出自己的会话（内存 + 已持久化，按 ID 去重，按 `updatedAt` 倒序，`limit` 默认 50、最大 1000）：`{sessions: [{sessionId, profile, provider, account, model, cwd, sessionRoot, createdAt, updatedAt, messageCount, inMemory, running, persisted, ephemeral, title}]}`，时间为 Unix 毫秒 |
| `POST /v1/sessions` | 新建会话 `{profile, cwd?, model?, provider?, api?, account?, reasoningEffort?, depth?, tools?, systemPrompt?, appendSystemPrompt?, callerTools?, toolApproval?}`（未知字段返回 400；`toolApproval` 只能收紧 profile 策略，会随会话持久化，恢复后仍生效），返回 201 + 会话视图 `{sessionId, profile, cwd, sessionRoot, provider, model, api, isStreaming, tools, pendingApprovals, persisted, reasoningEffort, requestedReasoningEffort, effortAdjusted, allowedEfforts, routing}` |
| `GET /v1/sessions/{id}` | 会话视图（同上）及运行状态；非 owner 或未知会话返回 404。所有 `/v1/sessions/{id}/*` 路由和带 `sessionId` 的 `/v1/chat` 在会话不在内存时会从磁盘恢复，见「会话持久化与恢复」 |
| `PATCH /v1/sessions/{id}` | `{reasoningEffort?, depth?, maxTurns?}`：maxTurns 立即调整回合上限（见「回合预算（maxTurns）」）；修改推理强度（下一次模型调用生效，运行中也可）；depth 仅在第一次 prompt 之前（否则 409）；不接受 `cwd`。返回 200 + 会话视图 |
| `DELETE /v1/sessions/{id}?purge=` | 删除自己的内存会话并中止运行，返回 `{"deleted":true, "inMemory":bool, "purged":bool}`；默认保留磁盘 JSONL（之后仍可按 ID 恢复），`?purge=true` 同时删除 JSONL；未知/非 owner 返回 404 |
| `POST /v1/sessions/{id}/prompt` | `{message, mode?: "steer"\|"follow_up", cwd?, reasoningEffort?, depth?}`，返回 202；`cwd` 仅断言原目录，`reasoningEffort` 粘性，`depth` 仅首个 prompt |
| `GET /v1/sessions/{id}/events` | SSE 事件流；会话离开内存（删除、空闲清理、服务关闭）时结束；会话文件还在时，重新订阅会从磁盘恢复会话 |
| `POST /v1/sessions/{id}/abort` | 中止当前运行 |
| `GET /v1/sessions/{id}/messages` | 消息历史（当前上下文；压缩后第一条是摘要消息） |
| `GET /v1/sessions/{id}/approvals` | 等待中的工具调用审批，见「工具调用审批」 |
| `POST /v1/sessions/{id}/approvals/{callId}` | `{decision: "approve"\|"deny", reason?}` 决定一次审批：200 / 未知 404 / 已决定 409 |
| `POST /v1/sessions/{id}/turns` | 调整回合预算 `{maxTurns}` \| `{addTurns}` \| `{stop:true}`，见「回合预算（maxTurns）」 |
| `POST /v1/sessions/{id}/compact` | 立即压缩上下文，可选 `{instructions}`；返回 `{compacted, tokensBefore, tokensAfter, summaryChars, firstKeptEntryId, durationMs, usage}`；运行中 409，摘要调用失败 502 |
| `POST /v1/chat` | 一次性调用：`{message, sessionId?, session?, stream?, timeoutSecs?, async?, callbackUrl?, webhookEvents?, reasoningEffort?, depth?, account?, profile?, model?, cwd?}`；顶层 `reasoningEffort` / `depth` 作用于新会话或 `sessionId` 指定的会话（depth 仅首个 prompt 之前）；顶层 `profile` / `model` / `cwd` 是 `session` 内相应字段的别名（见下文）；响应带 `model`、推理强度字段和 `routing` |
| `GET /v1/tasks/{id}` | 异步任务状态/结果/投递状态；未知、已过期或非 owner 返回 404 |

`/v1/chat` 请求体校验：
- 顶层 `profile` / `model` / `cwd` 等价于 `session` 里的同名字段。两处都给且值不同 ⇒ 400，例如 `cwd given both at top level and in session; put it in session.cwd`；相同则接受。带 `sessionId` 时 `profile` / `model` 不生效，`cwd` 仍会校验是否匹配原目录（同步、SSE、异步均如此）。
- 其它未知顶层字段 ⇒ 400。只能放在 `session` 里的会话选项（`provider`、`systemPrompt`、`appendSystemPrompt`、`api`、`tools`、`callerTools`、`toolApproval`、`maxTurns`、`onMaxTurns`、`maxTurnsAskTimeoutSecs`、`streamIdleTimeoutSecs`、`llmMaxRetries`）报 `unknown field 'systemPrompt'; session options go under "session": {...}`；其它字段报 `unknown field '<name>'; expected one of: message, sessionId, session, ...`。未知字段错误只包含字段名，不回显字段值。
- `session` 对象（以及 `POST /v1/sessions` 请求体）里的未知字段同样返回 400（serde 报 ``unknown field `profiel`, expected one of ...``）；不能传 `sessionRoot`、`workspaceRoot` 或 `allowedWorkspaceRoots`。
- 顶层 `reasoningEffort` / `depth` / `account` 的语义不变（`account` 顶层优先于 `session.account`）。

超时行为：
- `streamIdleTimeoutSecs`（默认 1800 秒，1..=7200，可按 provider / 账号 / profile / 请求覆盖，见「流空闲超时」）适用于 OpenAI Chat Completions、Responses 和 Anthropic；每次收到字节重置计时。超时按瞬时错误重试（`message_retry` 的 `kind: "idle_timeout"`），重试用尽后产生 `stopReason: "error"`、`errorMessage: "stream idle timeout after Ns"`。连接超时为 30 秒，初始响应头等待上限为 120 秒。
- `runTimeoutSecs`（profile，默认 `null`）限制整次运行（含工具和排队消息），对 HTTP、RPC、CLI 都生效。超时取消运行、记录 `run timed out` 警告，并发送 `agent_settled{aborted:true}`。
- 非流式 `/v1/chat` 的 `timeoutSecs` 覆盖全局 `chatTimeoutSecs`（默认 900 秒）。超时 abort 后最多再等 5 秒收尾，返回 HTTP **504**：`{sessionId, error: "timeout", text, messages}`，保留已收到的部分文本和消息。客户端提前断开不会取消运行，`timeoutSecs` 仍然有效；但还有别的请求需要这次运行时，不会因此中止。`stream:true` 不使用此等待上限（仍受流空闲和运行超时限制）。
- 两个 SSE 端点（`/v1/chat` 的 `stream:true` 与 `/events`）在没有事件时每 15 秒发一行注释（`:`），模型长时间思考时中间代理和客户端的读超时不会断开连接。
- 文件系统：工作目录、指令文件或会话文件所在的卷 30 秒没有响应（macOS 隐私授权弹窗未处理、外接盘或网络盘失联）时，用到该路径的请求返回 HTTP **503**，其它会话不受影响。路径恢复之前，再次访问立即返回 503。`DELETE ?purge=true` 返回 503 时，会话已经离开内存、运行已经中止，但文件可能还在，恢复后重试即可。文件工具与 `bash` 的启动同样限时 30 秒，`grep` / `find` 限时 300 秒；中止运行时不必等它们返回。
- 持久化：会话文件没有响应时，运行最多等 30 秒，之后照常继续。没写入的消息（包括因磁盘已满、没有权限等出错的，出错时上报 `session_persist_failed`）留在内存里，文件恢复后按顺序补写，历史中间不会缺一段；删除会话（保留文件）和关机之前也会再写一次。文件没有响应期间，会话不会被空闲清理；写入出错的会话照常清理。会话离开内存或服务退出时仍没写入的消息会丢失，日志里会有一条 WARN。
- 任务记录写不进去时，新的异步任务不会启动：没有响应返回 503；写入出错返回 500 `task could not be saved`，并上报 `store_write_failed`。

会话在创建、提交消息、运行结束时刷新空闲计时；读取信息/历史或订阅 SSE 不刷新计时。`serve` 每隔最多 60 秒（更短的非零 TTL 优先）清理超过各自 TTL 且未运行的会话，并记录日志；运行中的会话不会被空闲清理。删除/过期仅释放内存中的会话，JSONL 文件保留在磁盘，之后按旧 ID 访问会自动恢复（`DELETE ?purge=true` 才删除文件）。

每个 client 最多保留 `maxSessionsPerClient` 个会话（包括 chat 自动创建的会话）。达到上限时先清理该 client 已过期的空闲会话；仍满则创建返回 HTTP **429** `{"error":"too many sessions..."}`，可主动 DELETE 腾出名额。`cwd` 为空、不存在、不是目录、无法解析或没有可用的默认目录时返回 **400**；超出 profile 允许的范围返回 **403**（错误中注明 `allowedWorkspaceRoots` 与 `workspaceRoots`）；已绑定会话上断言另一个有效目录返回 **409**，不提交消息也不更改会话设置。无法恢复已保存的目录或边界同样返回 **409** `session cannot be resumed: ...`。

`/v1/chat` 不带 `sessionId` 时自动创建临时会话，使用独立的 `chatSessionTtlSecs`（默认 10 分钟），而非普通会话的 `sessionIdleTtlSecs`（默认 1 小时）。可用返回的 `sessionId` 继续对话；`stream:true` 时 ID 在响应头 `X-Session-Id` 中。继续对话会刷新计时，但不改变会话 TTL。三个配置字段都是顶层字段；两个 TTL 的 `0` 各自表示禁用过期，上限的 `0` 表示不限数量。

```bash
# 一次性调用，等待结果
curl -s localhost:7878/v1/chat -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"给 src/lib.rs 加单元测试并运行 cargo test","session":{"profile":"coder","cwd":"my-project","model":"gpt-6-astra","reasoningEffort":"high"}}'

# 查询可用模型
curl -s 'localhost:7878/v1/models?profile=coder' -H "Authorization: Bearer $BOT_TOKEN"

# 流式返回：SSE 事件，直到 agent_settled
curl -sN localhost:7878/v1/chat -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"列出文件","session":{"profile":"coder"},"stream":true}'
```

SSE 的 `event:` 名称与 pi 一致，依次有：
- `agent_start`
- `turn_start`
- `message_start` / `message_update`（`assistantMessageEvent`：`text_delta`、`toolcall_start/delta/end`、`done`、`error`）/ `message_end`
- `tool_execution_start` / `tool_execution_end`
- `approval_required` / `approval_resolved`：工具调用审批（仅在启用 `toolApproval` 时），见「工具调用审批」
- `turn_end`
- `agent_end`
- `agent_settled{aborted}`：本次运行结束的标志
- `compaction{reason, phase, tokensBefore, ...}`：上下文压缩开始/结束（见「上下文压缩」）

### 异步任务与 webhook（v0.4.0）

```bash
curl -i localhost:7878/v1/chat -H "Authorization: Bearer $BOT_TOKEN" -H 'content-type: application/json' \
  -d '{"message":"运行测试并总结","async":true,"callbackUrl":"https://bot.example/hooks/sub-bot","webhookEvents":"all"}'
# HTTP 202; Location: /v1/tasks/<id>
# {"taskId":"...","sessionId":"...","status":"running","statusUrl":"/v1/tasks/..."}
curl -s localhost:7878/v1/tasks/<id> -H "Authorization: Bearer $BOT_TOKEN"
```

- `async:true` 立即返回，客户端断开不取消任务；不能同时设置 `stream:true`。继续已有会话可传 `sessionId`；否则与同步 chat 一样创建临时会话。已有会话的排队/settled 语义与同步 chat 相同：结果覆盖本次订阅直到会话 settled 的消息。
- `callbackUrl` 覆盖 client 的 `webhookUrl`。仅接受 http/https（不允许 URL 用户名/密码）。覆盖地址的 host 必须匹配 `webhookAllowedHosts` 或默认 `webhookUrl` 的 host，否则 HTTP 400 `callback host not allowed`。`host` 允许任意端口，`host:port` 限定端口（省略端口时使用协议默认值）；不跟随 HTTP 重定向。默认 URL 的 host 隐式允许任意端口。请只允许可信目标，生产环境使用 HTTPS。
- 两个 URL 都未设置时仍能异步执行，只轮询、不投递。密钥文件不可读或 trim 后为空会阻止配置加载；密钥不进入 Debug、任务 JSON 或日志。webhook 日志不得含完整 URL、签名或正文。
- 任务 JSON 包括 `taskId`, `owner`, `sessionId`, `status`, `createdAt`/`finishedAt`（Unix 毫秒）, `result`, `error`, `delivery`。状态为 `running | succeeded | failed | timeout | aborted`；运行中结果/完成时间为 null。`result` 与同步 chat 响应一致，含 `text`, `messages`，正常结束还含 `usage`, `stopReason`, `error`, `aborted`。超时按 `timeoutSecs` / `chatTimeoutSecs` 取消运行，保留部分文本，任务状态为 `timeout`（轮询本身仍返回 200）。
- 任务与会话独立保留，完成后 `taskTtlSecs`（默认 3600 秒）由 sweeper 清理，运行中的任务不清理。任务和待投递队列仅在内存中，重启不恢复；关机中不接受新 chat，已有任务取消并收尾。投递不阻塞任务完成，进程退出不保证排空所有 webhook。
- `webhookEvents` 为 `final`（默认）、`progress`、`approval_required`、`turn_budget`、`issues`、`all`（= final + progress + approval_required + turn_budget）或它们的数组。`approval_required` 投递 `task.approval_required`（见「工具调用审批」）；`turn_budget` 投递 `task.turn_budget_low` / `task.turn_budget_exhausted`（见「回合预算（maxTurns）」）。完成（包括失败/超时/取消）发送 `task.completed`，`data` 为含结果的任务快照。`all` 另发送 `task.progress`：工具结束时 `{taskId,toolName,toolCallId,isError}`，assistant 消息结束时 `{taskId,text}`。每个任务使用一个队列按序投递，最终事件最后发送。`delivery` 是最近一次投递状态：`deliveryId,event,state`（pending/delivered/failed）, `attempts,lastStatus,lastError`；最终事件正文是投递前快照，最新投递状态请轮询。

Webhook 使用 `POST`、`Content-Type: application/json`，正文：

```json
{"deliveryId":"uuid","event":"task.completed","timestamp":1700000000,"data":{"taskId":"...","result":{"text":"...","messages":[]}}}
```

请求头：`X-SubBot-Event`、`X-SubBot-Delivery`（UUID）、`X-SubBot-Timestamp`（Unix 秒）、`User-Agent: sub-bot/0.4.0`。配置 secret 时另带 `X-SubBot-Signature: t=<秒>,v1=<小写十六进制 HMAC-SHA256>`；签名输入是 `"<t>."` 的 UTF-8 字节加**原始 HTTP 正文字节**（不要解析再序列化）。`t` 取自签名头，与 `X-SubBot-Timestamp` 相同；每次尝试重新取当前时间并签名，而 envelope 的 `timestamp`、delivery id 和原始正文在重试间保持不变，不能用正文里的时间戳代替 `t`。接收端可这样验证：

```python
import hashlib, hmac, time

def verify(secret: bytes, header: str, raw_body: bytes, tolerance=300):
    try:
        t, signature = header.split(",v1=", 1)
        if not t.startswith("t="):
            return False
        timestamp = t[2:]
        if abs(int(time.time()) - int(timestamp)) > tolerance:
            return False
        expected = hmac.new(secret, timestamp.encode() + b"." + raw_body,
                            hashlib.sha256).hexdigest()
        return hmac.compare_digest(expected, signature)
    except (ValueError, TypeError):
        return False
```

接收端尽快返回 2xx，并按 `X-SubBot-Delivery` 去重（重试使用相同 delivery id；每条 progress/final 事件各有自己的 id）。默认最多 6 次尝试（含首次），`webhookMaxAttempts` 可覆盖次数；每次尝试超时 10 秒（含错误响应体读取）。网络错误、超时、HTTP 408/429/5xx 会重试，其它 4xx 不重试；2xx 成功，3xx 不跟随重定向且不重试。指数退避从 1 秒开始逐次翻倍，加 0–10% 随机抖动，总等待上限 60 秒。429/503 响应的 `Retry-After`（非负整数秒或 HTTP-date，过去的日期按 0 秒处理）优先使用，仍限制为最多 60 秒；无效值回退到指数退避。

### stdio JSONL RPC（父进程直接拉起）

```bash
sub-bot --config sub-bot.json rpc --profile coder
```

stdin 每行一个命令，stdout 每行一个响应或事件（格式与 pi 的 `--mode rpc` 一致）：

```
→ {"id":"1","type":"prompt","message":"列出当前目录的文件","cwd":"../app"}
← {"id":"1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
← {"type":"tool_execution_start","toolName":"ls",...}
← {"type":"agent_settled","aborted":false}
```

模型和推理强度用全局参数指定：`sub-bot --model gpt-6.1-sol --reasoning-effort high rpc --profile coder`；模型路由用 `rpc --depth standard|deep|auto`。`rpc --resume <sessionId>` 恢复 `<sessionDir>/stdio/` 下的会话（ID 可从 `get_state` 取得）。

- `--cwd` 或 `--resume` 在启动时绑定目录；启动会话失败（例如恢复 ID 不存在或 `--cwd` 无效）会先输出 `{"type":"response","command":"start","success":false,...}`，再以非零状态退出。
- 两个参数都不传时，到第一条有效的会话命令才创建会话。首条 `prompt` 的 `cwd` 可以选目录；其它会话命令（例如 `get_state`）会绑定 profile 默认目录。`get_available_models`、空行和解析失败不会创建会话。默认目录不可用或会话上限等创建错误在首条会话命令时报告：返回带该命令 `id` 的失败响应，然后退出，不回退到其它目录。
- 绑定后 `prompt.cwd` 只是断言，失败只影响该命令；其它命令不接受 `cwd`。每个进程只有一个会话，换目录请启动另一个 `rpc`。未绑定就遇到 EOF 不产生空会话文件。

支持的命令：`prompt`（可选 `cwd`、`reasoningEffort`（粘性）、`depth`（仅首个 prompt））、`compact`（`{"instructions"?: string}` → 与 HTTP compact 相同的结果；运行中 `success:false`）、`set_reasoning_effort`（`{"level":"high"}` → `{requested, effective, adjusted, allowedEfforts}`）、`steer`、`follow_up`、`abort`、`approve`（`{"callId":"...","decision":"approve"|"deny","reason"?}`，见「工具调用审批」）、`get_messages`、`get_state`（含 `sessionId`、`cwd`、`sessionRoot`、`persisted`、`model`、`reasoningEffort`、`requestedReasoningEffort`、`effortAdjusted`、`allowedEfforts`、`routing`、`pendingApprovals`）、`get_available_models`。**关闭 stdin 等于关机**：请等收到 `agent_settled` 后再关闭。

## API key

sub-bot 按以下顺序查找 OpenAI **default 账号**的 key，取第一个命中的（来源存在但读取失败会直接报错，不会继续往下找）。命名账号只看账号块里声明的来源和受管存储，见「同一 provider 多账号」：

1. `--openai-key-file <路径>`
2. `OPENAI_API_KEY_FILE` 环境变量（指向文件）
3. 配置文件里声明的来源：`apiKeyFile`（文件）或 `providers.openai.apiKeyKeychain`（macOS Keychain），二选一
4. `OPENAI_API_KEY` 环境变量
5. 受管存储：`sub-bot keys set` 写入的位置——macOS 是 Keychain 条目 `sub-bot` / `openai/default`，Linux 是 `~/.config/sub-bot/keys/openai-default.key`（遵循 `$XDG_CONFIG_HOME`）。只在前 4 级都没有时才探测，所以 `keys set` 之后不写配置也能直接用；仅对启动必需的 provider 探测（不会为了“是否配置”去读 Keychain）。

key 文件只放 key 本身，首尾空白和换行会被去掉；文件读不到、为空或中间含空白时会明确报错，但报错不会包含文件内容。文件权限对 group/other 可读时会打一条警告，建议 `chmod 600`。日志只记录 key 的来源（变量名、路径或 Keychain 的 service/account 名，例如 `key_source=keychain service=sub-bot account=openai/default`），不记录 key；无论来源是什么，加载的 key 都会加入 issue 上报的脱敏列表。`ANTHROPIC_API_KEY` / `ANTHROPIC_API_KEY_FILE` 使用同一套机制，优先级见上方 Claude (Anthropic) 节。

**bash 工具的环境变量**：bash 子进程启动时总会剔除 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`SUB_BOT_TOKEN` 及对应的 `*_FILE` 变量，`allow` 也无法放行。其它变量由 profile 的 `shellEnv` 决定：默认 `inherit` 会继承其余变量；`allowlist` 只保留 `PATH`、`HOME`、`USER`、`LOGNAME`、`SHELL`、`LANG`、`LC_*`、`TERM`、`TZ`、`TMPDIR` 等基础变量和 `allow` 里的变量。如果你的环境里还有别的密钥（如 `AWS_*`、`GITHUB_TOKEN`），请写进 `deny`，或者直接用 `allowlist`。

**局限（同用户）**：这只能阻止 key 通过环境变量直接传给子进程。bash 和 sub-bot 以同一个系统用户运行，所以：

- 如果 key 来自环境变量，子进程仍可以读 `/proc/<sub-bot 的 pid>/environ`（Linux），里面是 sub-bot 启动时的环境，进程内 `unsetenv` 也清不掉；
- 如果 key 来自文件，子进程可以直接读这个文件（只要知道路径）；
- 内容中含有 key 的其它环境变量（不是上面这些变量名）不会被识别，需要自己加进 `deny` 或用 `allowlist`。

因此**推荐用 key 文件**，避免把 key 放进进程环境。把文件放在 `workspaceRoots` 外并不是权限隔离：默认策略允许选择外部目录，`bash` 也不受目录策略限制。请用操作系统权限隔离密钥和 agent（如单独的用户或容器/沙箱），不要只依赖路径约定。

## 密钥存储：macOS Keychain 与 `sub-bot keys`（v0.9.0；v0.10.3 起经 `/usr/bin/security` 读写）

除了手工维护 key 文件，sub-bot 可以自己保存 key：macOS 上存进登录钥匙串（Keychain，generic password），Linux 上写成权限 0600 的 key 文件。所有 `keys` 子命令都**绝不输出 key**：stdout、stderr、`--json` 和错误信息里只有路径、变量名或 Keychain 的 service/account 名。`keys` 不启动服务、不构造会话，也不创建日志目录（诊断只写 stderr）。

> **从 <= 0.10.2 升级上来的用户**：旧版本创建的 Keychain 条目的 ACL 绑定旧二进制，升级后第一次读取会弹授权对话框（launchd 下无人点击则超时）。在 GUI 终端里执行一次 `sub-bot keys reauth`（或 `sub-bot keys reauth --from-env`，或重新 `sub-bot keys set`），之后再 `launchctl kickstart -k gui/$(id -u)/com.dickwu.sub-bot`。只需做这一次，见下文「升级与后台运行」。

`--provider` 与 `--config` 是全局参数，放在 `keys` 前后都可以。

### 用 `sub-bot keys set` 保存 key

```bash
sub-bot keys set --provider openai                                  # 终端里交互输入，不回显
pbpaste | sub-bot keys set --provider anthropic                     # 管道：从 stdin 读到 EOF
sub-bot keys set --provider openai < ~/Downloads/openai.txt         # 重定向同理
sub-bot keys set --provider openai --file /etc/sub-bot/openai.key   # 写到指定文件（任何平台）
```

- **TTY 输入**：stdin 是终端时，在 stderr 提示 `Enter OpenAI API key for account 'default' (input hidden): `，关闭回显读取一行（支持退格、Ctrl-U 清空；Ctrl-C 取消，终端设置在任何退出路径上都会恢复）。不依赖 rpassword，直接用 termios。
- **管道 / 重定向输入**：读取全部 stdin。去掉首尾空白后必须恰好是一段不含空白的文本；多行或中间有空格报 `stdin must contain only the key`，为空报 `no key provided`。两种错误都不回显内容，读入的缓冲区用完即清零。不要把 key 写在命令行参数里（会进 shell 历史和 `ps`），`keys set` 也不接受位置参数。
- **存储位置**：`--file PATH` > macOS Keychain（service `sub-bot`，account `<provider>/<account>`；已存在则先删除再重建，让条目归属 `/usr/bin/security`）> Linux 受管文件 `~/.config/sub-bot/keys/<provider>-<account>.key`（遵循 `$XDG_CONFIG_HOME`）。
- **macOS 写入方式（v0.10.3）**：通过 Apple 的 `/usr/bin/security` 写入：spawn `security -i`，把 `add-generic-password -U -s sub-bot -a openai/default -l sub-bot -X <key 的 hex>` 写到它的 stdin——key 不出现在任何命令行参数里（`ps` 只能看到 `security -i`），不经 shell。写完立即 `find-generic-password -w` 读回比对，不一致或找不到都报错（`keychain tool failed (...)`）。写入时 service / account 只允许 `[A-Za-z0-9._/@:-]`（受管条目名天然满足；读取不受此限制）。
- **Linux 文件权限**：受管目录以 **0700** 创建；已存在的目录必须属于当前用户、不是符号链接、group/other 无任何权限，否则拒绝写入并提示 `chmod 700`（不会擅自改权限）。key 文件是 **0600**：先在同目录写一个 0600 临时文件并 `fsync`，再 `rename` 覆盖目标（**原子写**，不会留下写了一半的 key）；目标是符号链接时拒绝覆盖。`--file` 的父目录不存在时同样以 0700 创建。
- `--service NAME` 只在 macOS 可用（Linux 上报 `--service is only supported on macOS`），且不能和 `--file` 同时使用；`--quiet` 只打印第一行、不打印配置片段；`--account NAME` 默认 `default`，命名账号的片段写成 `accounts.<name>`（见「同一 provider 多账号」）。`keys` 的 `--account` 不读 `SUB_BOT_ACCOUNT`。
- 成功后打印可直接粘贴的配置片段。macOS：

```text
Saved OpenAI key for account 'default' to keychain (service=sub-bot, account=openai/default).
Add to your config:
  "providers": { "openai": { "apiKeyKeychain": {} } }
(Without this config entry the key is still found automatically as the last-resort source for account 'default'.)
```

Linux：

```text
Saved OpenAI key for account 'default' to /home/u/.config/sub-bot/keys/openai-default.key (mode 0600).
Add to your config:
  "providers": { "openai": { "apiKeyFile": "/home/u/.config/sub-bot/keys/openai-default.key" } }
(Without this config entry the key is still found automatically as the last-resort source for account 'default'.)
```

写入受管位置（默认 service 的 Keychain 条目或受管目录）时，不加配置也能被「API key」一节的第 5 级来源找到；写进配置则来源更明确，并且优先级高于 `OPENAI_API_KEY`。`--file` 或自定义 `--service` 写入的 key 必须按片段写进配置才会被使用。

### 配置 `apiKeyKeychain`（仅 macOS）

```jsonc
{
  "providers": {
    // {} = service "sub-bot"，account "openai/default"（即 `sub-bot keys set --provider openai` 写入的条目）
    "openai": { "apiKeyKeychain": {} },
    // 指向自己创建的任意条目；service / account 都可以单独省略
    "anthropic": { "apiKeyKeychain": { "service": "my-keys", "account": "claude-prod" } }
  }
}
```

- 命名约定：service 默认 `sub-bot`，account 默认 `<provider>/<account>`（当前即 `openai/default`、`anthropic/default`）。`security find-generic-password -s sub-bot`（不加 `-w`，只看属性）或在“钥匙串访问”里搜索 `sub-bot` 就能看到全部条目。`service` / `account` 给出时不能为空白；不认识的字段会被拒绝。
- `apiKeyKeychain` 与 `apiKeyFile`（含顶层 `apiKeyFile`）只能设置一个：`providers.openai: set only one of apiKeyFile / apiKeyKeychain`。`faux` 不支持。
- **读取方式（v0.10.3 起）**：spawn `/usr/bin/security find-generic-password -s <service> -a <account> -w`（绝对路径、不经 shell、stdin 为 /dev/null），stdout 即条目内容，读完即清零；退出码按 `OSStatus & 0xff` 映射（44 ⇒ 未找到、36 ⇒ 不允许交互、51 / 128 ⇒ 拒绝，见下表），stdout 绝不进入错误信息或日志。条目内容同样做 trim 与“只含 key”校验（否则报 `keychain item is not valid UTF-8 or is empty (...)`；`security` 对含不可打印字节的数据输出的 `0x…` hex 形式也视为非法）。v0.10.2 及以前直接用 Security.framework 读写，条目 ACL 因此绑定 sub-bot 二进制的 cdhash——这正是每次 brew upgrade 都要重新授权的原因，见下文。
- **安全取舍（请知悉）**：`/usr/bin/security` 创建的条目 ACL 为 `identifier "com.apple.security" and anchor apple`、partition `apple-tool:`，也就是说**以同一用户身份运行的任何进程**都能用 `security find-generic-password -s sub-bot -a openai/default -w` 不弹窗地读出 key（与 `gh`、go-keyring 等工具相同）。这和一个 0600 的 `apiKeyFile` 的保护强度相当（同用户可读、其它用户不可读、钥匙串锁定时不可读），但**不再**享受“只有 sub-bot 这个二进制能读”的 per-app ACL。如果你需要后者，请改用 `apiKeyFile`（或 `keys set --file`）并配合更严格的控制（专用用户、文件系统权限、FileVault）；或者自己用“钥匙串访问”创建条目并只信任 sub-bot——代价是每次升级后都要重新授权。
- 配置声明的条目不存在会直接报 `keychain item not found (service=..., account=...)` 并启动失败，**不会**悄悄回落到 `OPENAI_API_KEY` 或受管存储。
- 非 macOS 构建里配置 `apiKeyKeychain`，加载配置时就会报错：``providers.openai: apiKeyKeychain is only supported on macOS (this build targets linux); use apiKeyFile or `sub-bot keys set` (writes a 0600 key file)``。
- **Linux 不支持 libsecret / Secret Service**：它需要 glib/dbus 动态链接，与 musl 静态发布冲突，而且无头服务器通常没有 Secret Service 守护进程。Linux 上请用 `sub-bot keys set` 生成的 0600 key 文件。

### `keys list` / `keys delete` / `keys check`

```bash
sub-bot --config sub-bot.json keys list               # --json 输出 JSON；--provider openai 只看一个 provider
sub-bot keys delete --provider openai                 # macOS 删 Keychain 条目，Linux 删受管文件
sub-bot keys delete --provider openai --file k.key    # 删指定文件
sub-bot --config sub-bot.json keys check              # 按配置实际加载一次 key（触发 Keychain 授权）
sub-bot --config sub-bot.json keys reauth             # macOS：一次性迁移 <= 0.10.2 创建的 Keychain 条目，见「升级与后台运行」
```

**`list`** 汇总这些来源：`--openai-key-file` / `--anthropic-key-file`、`*_API_KEY_FILE`、配置里每个账号声明的 `apiKeyFile` / `apiKeyKeychain` / `apiKeyEnv`（含 `accounts.*`）、`*_API_KEY`，以及受管存储里发现的条目（Keychain service `sub-bot` 下形如 `<provider>/<account>` 的条目，或受管目录里的 `<provider>-<account>.key`）。判断状态时**不读取 key**：文件只看 metadata（`present (mode 0600)` / `missing` / `unreadable`），Keychain 只做属性搜索（`present` / `missing`；非 macOS 为 `unsupported`），环境变量只看是否设置（`set`）。`list` 只解析配置里与 key 有关的字段，不做完整的配置加载。

macOS 示例（列宽随内容变化）：

```text
PROVIDER   ACCOUNT  SOURCE                                           STATUS
openai     default  keychain service=sub-bot account=openai/default  present
openai     work     keychain service=sub-bot account=openai/work     present
anthropic  default  keychain service=my-keys account=claude-prod     missing
anthropic  default  env ANTHROPIC_API_KEY                            set
```

Linux 示例：

```text
PROVIDER   ACCOUNT  SOURCE                                                            STATUS
openai     default  managed key file /home/u/.config/sub-bot/keys/openai-default.key  present (mode 0600)
anthropic  default  config apiKeyFile /etc/sub-bot/anthropic.key                      present (mode 0600)
anthropic  default  env ANTHROPIC_API_KEY                                             set
```

`--json` 输出数组，`inConfig` 表示该来源是否写在配置里：

```json
[
  {
    "provider": "openai",
    "account": "default",
    "source": "managed key file /home/u/.config/sub-bot/keys/openai-default.key",
    "status": "present (mode 0600)",
    "inConfig": false
  }
]
```

什么都没找到时 stdout 为空，stderr 提示 ``no keys found (use `sub-bot keys set --provider <id>`)``。

**`delete`** 只删除受管位置（macOS Keychain 条目，可配合 `--service`；Linux 受管文件）或显式 `--file`，不会去删配置里 `apiKeyFile` 指向的任意文件：

```text
Deleted OpenAI key for account 'default' from keychain (service=sub-bot, account=openai/default).
```

条目不存在时报 `no key stored for openai/default` 并以非零状态退出。

**`check`** 先完整加载所选配置（未发现配置文件或使用 `--no-config` 时才用内置配置），再对每个将在启动时加载的账号（启动必需的账号、所有 `accounts.*` 命名账号，以及显式声明了 key 来源的 default 账号）按完整优先级加载一次 key，只打印成功/失败和来源；用 `--provider` 时只检查该 provider（即使配置不需要它）。任一失败退出码为 1：

```text
openai/default: ok (keychain service=sub-bot account=openai/default)
anthropic/default: skipped (not used by this configuration)
```

```text
anthropic/default: FAILED: keychain access denied (service=sub-bot, account=anthropic/default): approve sub-bot in the Keychain prompt, or run `sub-bot keys reauth` once to migrate items saved by sub-bot <= 0.10.2 (after that, upgrades need nothing)
Error: one or more API keys failed to load
```

**`reauth`**（仅 macOS；v0.10.3）把旧版本 sub-bot 创建的 Keychain 条目（ACL 绑定旧二进制）重建为 `/usr/bin/security` 拥有的条目，之后 `brew upgrade` 不再需要任何操作。目标是 service `sub-bot`（或 `--service NAME`）下 `<provider>/<account>` 形式的受管条目，加上 `--config` 里每个账号声明的 `apiKeyKeychain` 条目（给了 `--service` 时只保留该 service 的），可用全局 `--provider` 和 `--account NAME` 筛选，去重。每个条目：读取一次（旧条目会弹**一次**授权对话框——输入登录密码并点“始终允许”；受 `keychainTimeoutSecs` 与等待提示保护，不会挂起）→ 删除 → 经 `/usr/bin/security` 重建 → 读回比对。逐条报告，任一失败退出码非零：

```text
$ sub-bot --config sub-bot.json keys reauth
openai/default: migrated (keychain service=sub-bot account=openai/default)
anthropic/default: migrated (keychain service=my-keys account=claude-prod)
anthropic/ci: not found (keychain service=sub-bot account=anthropic/ci)
```

```text
openai/work: FAILED: keychain access denied (service=sub-bot, account=openai/work): approve sub-bot in the Keychain prompt, or run `sub-bot keys reauth` once to migrate items saved by sub-bot <= 0.10.2 (after that, upgrades need nothing) (keychain service=sub-bot account=openai/work)
Error: 1 keychain item(s) could not be migrated
```

- `--from-env`：不读旧条目，改从环境变量取 key——默认账号用 `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`，命名账号用配置里的 `apiKeyEnv`（没有则该条目 FAILED，提示用 `keys set --account`）。**零弹窗**，适合 ssh 场景：`OPENAI_API_KEY=... sub-bot keys reauth --from-env --provider openai`（注意 key 会进 shell 历史；或 `read -s OPENAI_API_KEY; export OPENAI_API_KEY`）。输出写成 `openai/default: migrated from env OPENAI_API_KEY (...)`。
- `--dry-run`：只列出目标与将要做的事（`would migrate from keychain` / `would migrate from env X` / `would fail: env X is not set`），**不读也不改**任何条目。
- `--json`：输出数组，每项 `{provider, account, service, item, status, source, error?}`，`status` 为 `migrated` / `not found` / `failed` / `would migrate` / `would fail`。
- 没有目标时打印 `no keychain items to migrate (service=sub-bot)`；非 macOS 打印 `keychain is only supported on macOS; nothing to do here (...)` 并以 0 退出。
- 日志（stderr，`--log-level debug` 可看细节）记录每个条目的每一步（读取、删除、重建、校验），只含 service/account 名。

### Keychain 错误码对照

sub-bot 把 Security.framework 返回的 OSStatus 映射成以下错误（括号里的 service/account 是实际条目名；错误信息从不包含条目内容）：

| OSStatus | 系统常量 | sub-bot 报错 | 常见原因与处理 |
|---|---|---|---|
| `-25300` | `errSecItemNotFound` | `keychain item not found (service=…, account=…)` | 条目不存在。配置里 `apiKeyKeychain` 指向的条目不存在 ⇒ 启动失败；第 5 级受管存储探测时视为“未命中”，继续报 key not found；`keys delete` 报 `no key stored for …`。用 `sub-bot keys set` 创建，或修正 service/account。 |
| `-25308` | `errSecInteractionNotAllowed` | `keychain interaction not allowed (…): the login keychain is locked and no UI is available; …` | 登录钥匙串已锁定且当前会话不能弹窗（ssh、无 GUI 的后台进程）。在同一会话先 `security unlock-keychain`，或从 GUI 登录会话 / LaunchAgent 启动。 |
| `-25293` | `errSecAuthFailed` | ``keychain access denied (…): approve sub-bot in the Keychain prompt, or run `sub-bot keys reauth` once to migrate items saved by sub-bot <= 0.10.2 (after that, upgrades need nothing)`` | 条目由 <= 0.10.2 创建、ACL 不信任当前二进制（典型：brew upgrade 之后），或授权失败。执行一次 `sub-bot keys reauth`，见下文「升级与后台运行」。 |
| `-128` | `errSecUserCanceled` | 同上（`keychain access denied (…)`） | 在授权弹窗里点了“拒绝”或取消。重新运行并选择“始终允许”。 |
| 其它 | — | `keychain error <code> (service=…, account=…)` | 读/写/删时 `<code>` 是 `/usr/bin/security` 的退出码（= OSStatus & 0xff，例如 1 为参数/用法错误）；属性搜索（`keys list`）时是 OSStatus，可用 `security error <code>` 查看含义。 |
| — | — | `keychain tool failed (service=…, account=…): <reason>` | `/usr/bin/security` 无法运行（`cannot run /usr/bin/security: …`）、被信号终止、写入的 service/account 含不允许的字符，或写入后读不回（`reported success but the item cannot be found` / `does not read back as the value given`）。reason 只含退出码 / IO 错误 / 名称规则。 |
| （超时） | — | `no answer from macOS Keychain within Ns (service=…, account=…): an authorization dialog is probably waiting …` | 读取在 `keychainTimeoutSecs` 内没有返回：多半是授权弹窗在等人点击（<= 0.10.2 创建的条目 + brew upgrade 换了二进制），或会话没有 GUI 显示弹窗。见下文「Keychain 读取超时」。 |

### 首次访问弹窗、升级与后台运行

- **v0.10.3 起 Keychain 访问不再弹窗，升级也无需任何操作**：`keys set` / `keys reauth` 经 `/usr/bin/security` 创建的条目，ACL 信任的是 Apple 的 `security` 工具而不是某个 sub-bot 二进制；之后无论哪个版本的 sub-bot 读取（都是 spawn `/usr/bin/security find-generic-password -w`）都不会弹窗，`brew upgrade` 后只需 `launchctl kickstart -k` 重启服务。安全取舍见上文「配置 `apiKeyKeychain`」一节。
- **为什么以前每次 brew upgrade 都要重新授权**（<= 0.10.2）：旧版本用 Security.framework（SecItemAdd）在 sub-bot 进程里创建条目，macOS 把创建者记为“可信应用”——但 Homebrew 的二进制只有 ad-hoc / linker 签名，没有稳定的 Team ID，所以 ACL 里存的是该二进制的 **cdhash**（`cdhash H"…"`），partition list 也是 `cdhash:<hash>`。每次升级都是一个新 cdhash，新二进制对 Keychain 来说就是另一个应用：GUI 会话里再弹一次授权（有人点击之前读取一直阻塞，v0.9.2 起有超时），没有 GUI（ssh、launchd 后台进程）时读取失败（`-25293` / `-25308`）或超时。用 `security add-generic-password -T /opt/homebrew/bin/sub-bot` 信任一个稳定路径也**没用**：ACL 存的仍是 cdhash 要求，partition 检查也基于 cdhash。
- **从 <= 0.10.2 升级后的一次性迁移**：旧条目的 ACL 还绑着旧二进制，0.10.3 第一次读它仍会弹一次窗（或在 launchd 下超时）。在**这台 Mac 的图形界面终端**里（不是 ssh）执行一次，三选一：
  - `sub-bot --config sub-bot.json keys reauth`：逐条读取旧条目（每条弹一次窗，输入登录密码并点 **“始终允许 / Always Allow”**）、删除并重建。带上服务用的 `--config`（若默认查找不能选到同一文件），这样配置里 `apiKeyKeychain` 指向的条目（命名账号、自定义 service）也会被迁移；`keys reauth --dry-run` 先看会动哪些条目。
  - `sub-bot keys reauth --from-env --provider openai`（`OPENAI_API_KEY` 已 export）：不读旧条目，零弹窗，ssh 下也能做。
  - `sub-bot keys set --provider openai`：重新输入 key，效果相同（新条目同样归属 `/usr/bin/security`）。
  然后重启后台服务：`launchctl kickstart -k gui/$(id -u)/com.dickwu.sub-bot`。之后的升级不再需要这一步。
- **用“钥匙串访问”或旧版 `security add-generic-password -T …` 自己创建的条目**：如果 ACL 信任列表里没有 `/usr/bin/security`（`security` 工具自己创建的条目默认信任它），0.10.3 读取时会弹一次“security 想要使用钥匙串中的机密信息”，点“始终允许”即可，以后不再弹；或直接 `keys reauth` 重建。只做属性搜索的 `keys list` 不读条目内容，从不弹窗；`keys check`、`keys reauth` 和服务启动会读取内容，都受下文「Keychain 读取超时」保护，不会无限挂起。
- **ssh 会话下钥匙串锁定**：ssh 登录不会解锁登录钥匙串，也无法弹窗，读取返回 `-25308`。在同一个 ssh 会话里先解锁再运行：

  ```bash
  security unlock-keychain ~/Library/Keychains/login.keychain-db   # 交互输入登录密码
  sub-bot --config sub-bot.json keys check
  ```

  解锁不会给旧条目授权：如果条目是 <= 0.10.2 创建的（ACL 不信任 `/usr/bin/security`），ssh 下仍会失败——用 `keys reauth --from-env`（零弹窗）或在 GUI 会话里做一次 `keys reauth`。
- **LaunchAgent（可用）vs LaunchDaemon（不可用）**：要让后台常驻的 `sub-bot serve` 使用 Keychain，请用 **LaunchAgent**：plist 放在 `~/Library/LaunchAgents/`，以登录用户身份在其会话中运行，能访问该用户（已解锁的）登录钥匙串，示例 plist 与加载方式见下文「LaunchAgent 示例与 brew upgrade 之后」。**LaunchDaemon**（`/Library/LaunchDaemons/`，系统级、通常以 root 运行、不属于任何用户登录会话）没有登录钥匙串可用，Keychain 来源会失败——这种部署请改用 `apiKeyFile` 或 `keys set --file` 写出的 0600 key 文件。Homebrew tap 的 formula 没有提供服务定义，launchd plist 需要自己编写（可参考下文示例）。
- **无头部署（ssh、LaunchDaemon、没有人看屏幕的机器）**：推荐直接用 `apiKeyFile`（或 `keys set --file` 写出的 0600 key 文件），完全绕开 Keychain 授权弹窗。
- **启动失败即退出**：Keychain 读取只发生在启动阶段（不做运行期懒加载，避免服务运行中突然弹窗或挂起）。失败时 sub-bot 直接退出并上报 `startup_failed` issue，消息为上表中的 Keychain 错误文本（只含 service/account 名，不含 key）。同样，`provider ... is not configured`、`... API key not found for account ...`、`account '...' is not configured for provider ...` 这类 key 配置错误（只含 provider / 账号 / 环境变量名 / 配置路径）会原样显示，issue details 为 `{"reason": "key_config"}`；key 文件读取失败等其它错误只显示通用的 `service initialization failed (check provider and key configuration)`。部署 LaunchAgent 前先在 GUI 终端里跑一次 `sub-bot keys check`。

### LaunchAgent 示例与 brew upgrade 之后

示例 `~/Library/LaunchAgents/com.dickwu.sub-bot.plist`（把 `/Users/you` 换成自己的 home 目录）：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.dickwu.sub-bot</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/homebrew/bin/sub-bot</string>
    <string>--config</string>
    <string>/Users/you/.config/sub-bot/sub-bot.json</string>
    <string>--log-dir</string>
    <string>/Users/you/Library/Logs/sub-bot</string>
    <string>--log-level</string>
    <string>info</string>
    <string>serve</string>
    <string>--bind</string>
    <string>127.0.0.1:7878</string>
    <string>--unix-socket</string>
  </array>
  <key>WorkingDirectory</key>
  <string>/Users/you</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>HOME</key>
    <string>/Users/you</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ProcessType</key>
  <string>Standard</string>
  <key>StandardOutPath</key>
  <string>/Users/you/Library/Logs/sub-bot/launchd.out.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/you/Library/Logs/sub-bot/launchd.err.log</string>
</dict>
</plist>
```

- launchd 启动的进程 PATH 很短，`EnvironmentVariables` 里补上 Homebrew 路径，模型调用的 `bash` 工具才能找到 `git`、`cargo` 等命令；启动早期的错误（例如 Keychain 超时）在 `launchd.err.log` 里。
- launchd **不展开 `~` 和 `$HOME`**，plist 里必须写绝对路径。终端里若设置了不同的 `XDG_CONFIG_HOME`，请给 `run`、`ask` 等命令传入与 plist 一致的 `--config /Users/you/.config/sub-bot/sub-bot.json`。Apple Silicon 上 Homebrew 的路径是 `/opt/homebrew/bin/sub-bot`，Intel Mac 是 `/usr/local/bin/sub-bot`（`brew --prefix` 可确认）。
- `--config` / `--log-dir` / `--log-level` 是全局参数，可以写在 `serve` 前面；`--unix-socket` 不带值时监听 `<dataDir>/sub-bot.sock`（macOS 默认 `~/Library/Application Support/sub-bot/sub-bot.sock`），带路径则监听该路径。issues.log 也写在 `--log-dir` 指定的目录里。
- 加载 / 查看 / 卸载：

  ```bash
  plutil -lint ~/Library/LaunchAgents/com.dickwu.sub-bot.plist
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.dickwu.sub-bot.plist
  launchctl print gui/$(id -u)/com.dickwu.sub-bot | grep -E 'state|pid|last exit'
  curl -s http://127.0.0.1:7878/v1/health          # {"ok":true}
  launchctl bootout gui/$(id -u)/com.dickwu.sub-bot  # 卸载（修改 plist 后先 bootout 再 bootstrap）
  ```

**brew upgrade 之后**（v0.10.3 起）：

```bash
launchctl kickstart -k gui/$(id -u)/com.dickwu.sub-bot
```

`brew upgrade` 只替换磁盘上的二进制，**不会重启服务**：在 `kickstart` 之前老进程继续用旧二进制运行（新版本的修复都还没生效）；`-k` 先结束正在运行的实例再重新启动。Keychain 条目由 `/usr/bin/security` 拥有，新二进制读取不弹窗、不需要重新授权。

**只在从 <= 0.10.2 升级到 0.10.3+ 时做一次**（旧条目的 ACL 还绑着旧二进制）：

1. 在**这台 Mac 的图形界面终端**里（不是 ssh）执行：

   ```bash
   sub-bot --config /Users/you/.config/sub-bot/sub-bot.json keys reauth
   ```

   每个旧条目弹一次授权对话框，输入登录密码并点 **「始终允许」（Always Allow）**；输出 `<provider>/<account>: migrated (…)` 表示该条目已重建。确保选中服务使用的配置（必要时带上相同的 `--config`），配置里 `apiKeyKeychain` 指向的条目（命名账号、自定义 service）才会一起迁移。不想点窗（或只有 ssh）就用 `sub-bot keys reauth --from-env --provider anthropic`（先 export `ANTHROPIC_API_KEY`），或重新 `sub-bot keys set --provider anthropic`。`FAILED: …` 见上文错误码对照。
2. 重启后台服务：

   ```bash
   launchctl kickstart -k gui/$(id -u)/com.dickwu.sub-bot
   ```

如果跳过第 1 步就让服务重启（`kickstart`、重新登录、重启机器或进程崩溃），后台服务会等待一个没人点击的对话框，`keychainTimeoutSecs`（默认 30 秒）后以 `no answer from macOS Keychain …` 启动失败退出（上报 `startup_failed` issue）；`KeepAlive` 让 launchd 立即再拉起它（两次启动至少间隔 `ThrottleInterval` 10 秒），每次都同样等待、超时、退出——服务陷入重启循环。此时补做第 1 步即可：迁移之后下一次自动重启就会成功（也可以再执行一次第 2 步立即重启）。

### Keychain 读取超时（v0.9.2）

授权弹窗出现时，Keychain 读取（v0.10.3 起是 `/usr/bin/security` 子进程；之前是 Security.framework 调用）会一直阻塞到有人点击。v0.9.1 及以前，`serve` 和 `sub-bot keys check` 会因此无限挂起且没有任何日志。v0.9.2 起每次 Keychain 读取都放在独立线程上并限时等待（v0.10.3 起正常情况下不会再出现弹窗，只有 <= 0.10.2 创建、尚未 `keys reauth` 的条目才会）：

- **超过 1 秒仍未返回**（正常读取远快于此，不会产生噪音）：记一条 WARN 日志 ``waiting for macOS Keychain authorization for sub-bot/openai/default — check for a dialog on the Mac's screen and choose "Always Allow"; then run `sub-bot keys reauth` once so later upgrades need no re-authorization``（service/account 为实际条目名）；`serve` / `run` / `rpc` 还会上报一个 `keychain_waiting` issue（severity `warn`，details `{service, account}`）。`keys check` / `keys list` 把同一行提示打到 stderr（stdout 只放结果）。
- **超过 `keychainTimeoutSecs`（全局配置，默认 30，必须 >= 1；`--keychain-timeout-secs` / `SUB_BOT_KEYCHAIN_TIMEOUT_SECS` 覆盖）**：该次读取失败，报 ``no answer from macOS Keychain within 30s (service=sub-bot, account=openai/default): an authorization dialog is probably waiting (the item was saved by sub-bot <= 0.10.2 and the binary changed, e.g. after `brew upgrade`) or this session has no GUI to show it; click "Always Allow" in the dialog, then run `sub-bot keys reauth` once (or `sub-bot keys reauth --from-env` / `sub-bot keys set`) so later upgrades need nothing, or use apiKeyFile for headless use (ssh / LaunchDaemon)``。处理方式与其它 Keychain 错误相同：启动必需的账号 ⇒ `serve` 退出并在 `startup_failed` issue 里显示这条消息（details `{"reason": "keychain"}`）；可选账号 ⇒ 只有该账号标记为不可用（`account_unavailable` issue），服务照常启动。`keys check` 把该账号报告为 `FAILED: no answer from macOS Keychain ...` 并以非零状态退出；`keys list` 的状态列显示 `unknown (no answer from macOS Keychain ...)`。
- 超时后被放弃的读取线程（及其 `security` 子进程）可能一直阻塞到有人响应弹窗；sub-bot 不等待它，进程退出也不受影响。之后再点“始终允许”不会让本次已失败的启动恢复，重新启动即可。

## 同一 provider 多账号（v0.9.0）

同一个 provider 可以配置多份凭据（“账号”），例如公司 / 个人两个 OpenAI 组织、一个经代理转发的 key。每个账号在启动时各自建立一个 provider 实例（按 `(provider, account)` 区分），profile 决定默认账号和调用方能选哪些账号。账号名只能是 `[A-Za-z0-9_.-]{1,64}`；**账号名会出现在响应、日志和 issue 里，key 永远不会**。

### 配置 `accounts` / `defaultAccount`

```json
{
  "defaultProvider": "openai",
  "defaultModel": "gpt-6.1-sol",
  "apiKeyFile": "/etc/sub-bot/openai.key",
  "providers": {
    "openai": {
      "baseUrl": "https://api.openai.com/v1",
      "defaultAccount": "default",
      "failoverCooldownSecs": 120,
      "accounts": {
        "work": {
          "apiKeyFile": "/etc/sub-bot/openai-work.key",
          "organization": "org_abc123",
          "project": "proj_xyz789",
          "fallbackAccounts": ["default"]
        },
        "proxy": {
          "apiKeyEnv": "OPENAI_API_KEY_PROXY",
          "baseUrl": "http://localhost:9000/v1"
        },
        "personal": {}
      }
    },
    "anthropic": {
      "apiKeyFile": "/etc/sub-bot/anthropic.key",
      "accounts": {
        "ci": { "apiKeyFile": "keys/anthropic-ci.key" }
      }
    }
  },
  "profiles": {
    "coder": {
      "model": "gpt-6.1-sol",
      "account": "work",
      "allowedAccounts": ["work", "proxy"],
      "llmMaxRetries": 1,
      "workspaceRoots": ["./work"]
    },
    "reviewer": {
      "model": "gpt-6-astra",
      "tools": ["preset:readonly"],
      "workspaceRoots": ["./work"]
    },
    "claude-ci": {
      "provider": "anthropic",
      "account": "ci",
      "allowedAccounts": ["*"],
      "workspaceRoots": ["./work"]
    }
  },
  "clients": [
    { "name": "dev-bot", "tokenSha256": "REPLACE_ME", "profiles": ["coder", "reviewer", "claude-ci"] }
  ]
}
```

- **账号块** `providers.<id>.accounts.<name>`：key 来源 `apiKeyFile`（相对路径相对于配置文件目录）| `apiKeyKeychain`（仅 macOS，`{}` = service `sub-bot` / account `<provider>/<name>`）| `apiKeyEnv`（变量名须匹配 `^[A-Z_][A-Z0-9_]*$`，会自动加入 bash 子进程剔除列表）三选一；三者都省略（如上例 `personal: {}`）时使用受管存储，即 `sub-bot keys set --provider openai --account personal` 写入的位置。可选 `baseUrl`（覆盖 provider 级 `baseUrl`）、`organization` / `project`（仅 openai，作为 `OpenAI-Organization` / `OpenAI-Project` 请求头发送到对话、Responses 和 `/models` 请求）、`fallbackAccounts`（见下文 failover）。不认识的字段会被拒绝。
- **向后兼容**：旧写法全部属于账号 `default`——顶层 `apiKeyFile`、`providers.<id>.apiKeyFile` / `apiKeyKeychain`、`--openai-key-file` / `--anthropic-key-file`、`OPENAI_API_KEY[_FILE]` / `ANTHROPIC_API_KEY[_FILE]`、`OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL`。也可以显式写 `accounts.default`，但与旧字段同时出现会启动报错：`providers.openai: apiKeyFile/apiKeyKeychain and accounts.default are both set; keep one`。命名账号**不会**读取 CLI key 文件和 `*_API_KEY*` 环境变量。
- `defaultAccount`：没有指定账号时使用的账号（默认 `default`），必须是 `default` 或 `accounts` 里的名字。`faux` 只有 `default`，不支持 `accounts` / `defaultAccount`。
- **启动加载**：所有配置的账号都在启动时一次性加载（不懒加载）。被 profile 作为 `account` 引用的账号（含未写 `account` 时的默认账号）以及默认 provider、全局默认模型推断出的 provider 的默认账号是**必需**的，失败即启动失败（例如 anthropic 只被 `profiles.claude = {provider: anthropic, account: ci}` 使用时，只要求 `anthropic/ci`，`anthropic/default` 不必配置，`keys check` 也会将其显示为 skipped）；其余账号失败只 `warn`（日志 `account unavailable`）并上报 `account_unavailable` issue（scope 含 `provider` / `account`，details 只有失败类别），之后选择它的请求返回 400 `account 'x' of provider openai is unavailable (...)`（不含启动错误细节）。
- 每个加载成功的 key 都会加入 issue 脱敏列表；日志 `api key loaded` 带 `provider`、`account`、`key_source`（路径 / 变量名 / Keychain 条目名）。
- 校验错误示例：`providers.openai.accounts.work: set only one of apiKeyFile / apiKeyKeychain / apiKeyEnv`、`providers.anthropic.accounts.ci: organization/project are only supported for openai`、`providers.openai: defaultAccount 'x' is not defined in accounts`、`profile 'coder': account 'work' is not configured for provider openai`、`profile 'coder': allowedAccounts must include its own account 'work'`。

准备 key（macOS 存 Keychain，Linux 存 `~/.config/sub-bot/keys/<provider>-<account>.key`）：

```bash
sub-bot keys set --provider openai                      # default 账号
sub-bot keys set --provider openai --account personal   # 不写来源的命名账号直接用受管存储
sub-bot --config sub-bot.json keys list
sub-bot --config sub-bot.json keys check                # 按配置加载所有账号一次
```

### profile 的 `account` / `allowedAccounts` / `fallbackAccounts`

- `account`：会话默认账号，缺省为该 provider 的 `defaultAccount`。只对 profile 自己解析出的 provider 生效；请求把 provider 换成别的 provider 时，用那个 provider 的默认账号。
- `allowedAccounts`：调用方可以选择的账号。缺省只允许自身 `account`；`["*"]` 允许该 provider 所有已加载账号；显式列表必须包含自身账号。
- `fallbackAccounts`：覆盖账号级 `fallbackAccounts`（见 failover）。

### 会话 / 请求指定账号

| 入口 | 写法 |
|---|---|
| `POST /v1/sessions` | `{"profile": "coder", "account": "proxy"}` |
| `POST /v1/chat`（含 `async: true` 任务） | 顶层 `"account"` 或 `"session": {"account": ...}`（顶层优先）；带 `sessionId` 时忽略——账号是会话属性，不能中途修改 |
| CLI | `sub-bot run --account proxy "hi"`、`rpc --account`、`ask --account`、`probe-efforts --account`；环境变量 `SUB_BOT_ACCOUNT` |

不在 `allowedAccounts` 里的账号（包括根本不存在的账号，二者不区分，避免泄露账号是否存在）⇒ `AccountNotAllowed`：HTTP **403** `{"error": "account 'work' is not allowed in profile 'reviewer' (allowedAccounts)"}`；`run` 直接报错退出；`rpc` 先输出一行 `{"type":"response","command":"start","success":false,"error":"..."}` 再以非零状态退出。

CLI 的 `--account` 是 `run` / `rpc` / `ask` / `models` / `probe-efforts` 各自的参数（写在子命令之后），不是全局参数：`keys set|delete` 自己的 `--account` 表示要写入/删除的账号，且不受 `SUB_BOT_ACCOUNT` 影响。

### 响应与可观测性

- 会话视图（`POST/GET/PATCH /v1/sessions`，也即 `ask --json` 结尾的 `session_state` 行）、RPC `get_state`：`account` = 会话账号。
- `/v1/chat` 响应、`async` 任务的 `result`、`run --json`：`account` = 最近一次模型调用**实际使用**的账号（failover 后可能与会话账号不同）；每条 assistant 消息也带 `account`。
- `/v1/profiles`：每个 profile 多了 `account`、`allowedAccounts`（缺省展开为 `[account]`，`*` 展开为已加载账号）、`fallbackAccounts`。
- `/v1/models?provider=openai&account=work` / `sub-bot --provider openai models --account work`：只查该账号的模型目录；`account` 必须同时给 `provider`（否则 400 `account filter requires provider`），且必须是该 client 某个 profile 允许的账号（否则 403）。模型目录缓存按 provider+account 分开（10 分钟），`latest:` 深度模型别名按会话账号的目录解析。
- issue 的 scope 带 `account`；日志 `session created` 与 `session_run` span 带 `account`。

### 账号 failover（`fallbackAccounts`）

主账号遇到 **429 限流或额度耗尽（`insufficient_quota` / “exceeded your current quota”）**、且这次调用还没有输出任何内容时，自动用同一请求切换到 `fallbackAccounts` 中下一个已加载的账号（profile 的 `fallbackAccounts` 优先，否则用主账号的账号级 `fallbackAccounts`）。fallback 账号来自配置的显式列表，不需要出现在 `allowedAccounts` 里；未加载成功的 fallback 账号会被跳过。

- 认证错误（401/403）、Anthropic `overloaded_error`、其它 5xx 不切换；已经输出了内容之后的错误也不切换。
- 切换前先用完 provider 自身的重试（`llmMaxRetries`，默认 3 次指数退避）。配置了 fallback 的 profile 建议把 `llmMaxRetries` 调低（如 1）以便更快切换。
- 被切走的账号冷却 `providers.<id>.failoverCooldownSecs` 秒（默认 60）：冷却期内新的调用把它排到链尾；所有账号都在冷却时仍按原顺序尝试。
- 每次切换上报一条 warn issue `account_failover`（details `{from, to, reason: "rate_limit"|"quota", attempt}`，scope.account 更新为新账号），事件流里是一次 `message_retry`（reason `account failover: work -> default (quota)`），客户端应丢弃此前的部分输出。

## 内置工具与预设

| 工具 | 风险 | 说明 | `default` | `no-shell` | `readonly` |
|---|---|---|:-:|:-:|:-:|
| `read` | read_fs | 读取 UTF-8 文本文件 | ✓ | ✓ | ✓ |
| `ls` | read_fs | 列目录 | ✓ | ✓ | ✓ |
| `grep` | read_fs | 正则搜索文件内容（内嵌 ripgrep） | ✓ | ✓ | ✓ |
| `find` | read_fs | 按 glob 查找文件/目录（内嵌 ripgrep 的 `ignore` 遍历器） | ✓ | ✓ | ✓ |
| `edit` | write_fs | 精确文本替换 | ✓ | ✓ | |
| `write` | write_fs | 覆盖写文件 | ✓ | ✓ | |
| `bash` | exec | 从会话 cwd 启动 `sh -c`，不限制文件访问 | ✓ | | |
| `clock` | safe | 当前 UTC 时间（需显式列出） | | | |
| `http_fetch` | network | 受 host 白名单限制的 GET（需显式列出） | | | |

profile 的 `tools` 不填时等于 `preset:default`。`read` / `write` / `edit` / `ls` / `grep` / `find` 的路径以会话 `cwd` 为基准，按词法拒绝绝对路径和 `..`，不保证符号链接解析后仍在 cwd 中。

### `grep` / `find`：内嵌 ripgrep 引擎

`grep` 和 `find` **在进程内嵌入 ripgrep 的搜索引擎**——直接链接 ripgrep 项目（[BurntSushi/ripgrep](https://github.com/BurntSushi/ripgrep)）的库 crate：`grep-searcher`、`grep-regex`（及 `grep-matcher`）、`ignore`（并行、遵守 `.gitignore` 的遍历器）和 `globset`。**不需要安装 `rg`**，也不会启动任何子进程；宿主机上没有 `rg` / `grep` / `find` 时模型也能搜索。语义尽量与 `rg` 一致：

- 遵守 `.gitignore`（git 仓库内）、`.ignore`、`.rgignore`、全局 gitignore、`.git/info/exclude` 及父目录中的这些文件；默认跳过隐藏文件；遍历中不跟随符号链接，但不校验起始路径的物理边界；`.git` 目录始终跳过（即使 `hidden=true`）。
- 二进制文件（含 NUL 字节）整体跳过；每行输出最多 500 字符（超出标注 `… [line truncated: N chars]`），整体输出最多 50,000 字节。
- 并行遍历后按路径排序，输出稳定；路径相对会话 cwd，可直接交给 `read` / `edit`。
- 截断时附带提示，例如 `[truncated (limit 100): showing 100 of 2345 matching lines in 87 file(s); refine pattern/path/glob/type, use outputMode=files_with_matches/count or raise limit (max 1000)]`。
- 搜索在阻塞线程池上运行，会话 abort / 工具取消时尽快停止（返回 `grep aborted` / `find aborted`）。权限不足等读取失败不致命，在输出末尾汇总（`[N path(s) could not be read and were skipped, e.g. ...]`）。

`grep` 参数：

| 参数 | 默认 | 说明 |
|---|---|---|
| `pattern` | 必填 | 正则（Rust regex 语法）；非法时报错 `invalid regex: ...` |
| `path` | `.` | 文件或目录（相对 cwd，拒绝绝对路径和 `..`；不存在报 `path not found`） |
| `glob` | – | 字符串或数组，同 `rg -g`：`"*.rs"`、`["src/**", "!*.min.js"]`；`!` 前缀表示排除；不含 `/` 的 glob 匹配任意层级文件名 |
| `type` | – | ripgrep 文件类型（字符串或数组），如 `rust`、`py`、`ts`；未知类型报 `unknown file type '...'` |
| `ignoreCase` | – | `true` 强制不区分大小写，`false` 强制区分；设置后覆盖 `smartCase` |
| `smartCase` | `true` | 同 `rg -S`：pattern 全小写时不区分大小写 |
| `fixedStrings` | `false` | 按字面量匹配 |
| `wordRegexp` | `false` | 只匹配整词 |
| `multiline` | `false` | 允许跨行匹配（pattern 可含 `\n`）；`.` 默认不匹配换行，需要时用 `(?s)` |
| `context` / `before` / `after` | `0` | 上下文行数（最多 20）；`before` / `after` 覆盖 `context` |
| `hidden` | `false` | 搜索隐藏文件 |
| `noIgnore` | `false` | 不遵守 ignore 文件 |
| `maxCount` | – | 每个文件最多匹配数（`>= 1`），触达时附提示 |
| `limit` | `100` | 返回的匹配行数上限（`files_with_matches` / `count` 下为文件数），最多 1000 |
| `outputMode` | `content` | `content`：`path:line:text`，上下文行 `path-line-text`，不连续的行组（含跨文件）之间用 `--` 分隔；`files_with_matches`：每行一个路径；`count`：`path:匹配行数` |

没有匹配时返回 `No matches found`（不是错误）。结果的 `details`：`{matches, filesMatched, filesSearched, shown, truncated, binarySkipped, errors, elapsedMs}`。

`find` 参数：`pattern`（必填，glob；不含 `/` 时匹配文件名，如 `"*.rs"`；含 `/` 时匹配相对 `path` 的路径，如 `"src/**/mod.rs"`，`*` 不跨目录、`**` 跨目录）、`path`（默认 `.`）、`type`（`file` 默认 / `dir` / `any`）、`hidden`、`noIgnore`、`maxDepth`（1 = 直接子项）、`limit`（默认 200，最多 5000）。输出相对 cwd 的路径、排序、每行一个，目录带尾部 `/`；截断时附 `[truncated: showing N of M paths; ...]`，没有结果返回 `No files found`。`details`：`{matches, shown, truncated, entriesVisited, errors, elapsedMs}`。
## 回合预算（maxTurns）

`maxTurns` 是单次 run（一次 prompt 及其工具循环）里**模型调用次数**的上限，默认 150。只有调用方（主 agent）能设置和调整它：没有任何封顶，模型也没有可以延长回合的工具。

- **配置**：profile `maxTurns`（>= 1，默认 150）、`onMaxTurns`（`stop` 默认 | `ask` | `summarize`）、`maxTurnsAskTimeoutSecs`（>= 1，默认 600）。`maxTurns: 0` 等非法值在加载配置时报错。
- **按会话 / 请求覆盖**：`POST /v1/sessions` 或 `/v1/chat` 的 `session` 对象里写 `maxTurns` / `onMaxTurns` / `maxTurnsAskTimeoutSecs`，覆盖 profile 的值（非法值 ⇒ 400；放在 chat 顶层 ⇒ 400 提示放进 `"session"`）。这些值与 `toolApproval` 一样写进会话文件，重启恢复后仍然有效。CLI：`run` / `ask` / `rpc` 支持 `--max-turns N`（>= 1）与 `--on-max-turns stop|ask|summarize`；`ask --session <id> --max-turns N` 先通过下面的 turns 接口调整已有会话（`--on-max-turns` 只对新会话有效），`run --resume <id> --max-turns N` 同理。
- **运行中调整**：上限在每次模型调用前读取，修改立即作用于正在进行的 run，也保留给该会话之后的 run（只在内存里；重启恢复后回到创建时的值）。降到已用回合以下 ⇒ run 在下一次检查时达到上限。

| 方法和路径 | 说明 |
|---|---|
| `POST /v1/sessions/{id}/turns` | 请求体恰好一个：`{"maxTurns":N}`（绝对值，>= 1）\| `{"addTurns":N}`（可为负，结果至少 1）\| `{"stop":true}`（停止暂停在上限的 run，没有暂停 ⇒ 409）。200 响应 `{"sessionId","maxTurns","previous","turnsUsed","running","paused"}`（空闲时 `turnsUsed` 为 0）；请求体非法 ⇒ 400；未知会话 / 非 owner ⇒ 404 |
| `PATCH /v1/sessions/{id}` | 也接受 `{"maxTurns":N}`（同上） |
| `GET /v1/sessions/{id}` | 会话视图带 `maxTurns` 与 `turnBudget:{maxTurns, onMaxTurns, askTimeoutSecs, running, paused, turnsUsed, pause?, lastRun?}`；暂停时 `pause:{turnsUsed, maxTurns, timeoutSecs, pausedAt, expiresAt}` |

```bash
sub-bot turns <sessionId> --add 50        # 或 --set 300 / --stop；连接参数同 ask（--url / --socket / --token-file），打印 JSON 响应
```

RPC：`{"id":"9","type":"set_max_turns","maxTurns":300}`（或 `"addTurns":50` / `"stop":true`），响应 `data` 与 HTTP 相同，失败时 `success:false`；`get_state` 带 `maxTurns` 与 `turnBudget`。

### 达到上限

“达到上限”指模型调用前已用回合 >= maxTurns。按 `onMaxTurns`：

- **stop**（默认）：run 结束，`run_outcome` 为 `max_turns`（照旧上报 `max_turns` issue）。最终结果的错误文本为 `max_turns reached (150/150 turns used); continue by sending another prompt with sessionId <id>`。
- **summarize**：再做一次**不带工具**的模型调用（不计入回合），先注入一条用户消息 `[sub-bot] Turn limit reached. Do not call tools; summarize progress, what remains, and next steps.`；结果仍是 `max_turns`。
- **ask**：在模型调用之前暂停，等待调用方：提高上限（新上限 > 已用回合）⇒ 继续；`stop` ⇒ 停止；abort / 会话删除 / runTimeout ⇒ 中止；`maxTurnsAskTimeoutSecs` 超时 ⇒ 停止。暂停期间会话视图 `turnBudget.paused: true`，`isStreaming` 和异步任务状态保持 running。

最终结果（`/v1/chat` 同步 / 异步、`run --json`、`ask --json` 的 `session_state`、`ask --async`）总是带 `sessionId`、`turnsUsed`、`maxTurns`；因上限结束时另加 `stopReason: "max_turns"` 与 `canContinue: true`——用同一个 `sessionId` 再发一条消息即可继续（需要时先提高上限）。文本模式下 `run` / `ask` 在 stderr 打印 `max_turns reached (N/M). Continue: sub-bot ask --session <id> "<message>" (add --max-turns N to raise the budget)` 并以非零退出码结束（`run` 提示的是 `sub-bot run --resume <id>`）。

`ask --auto-extend-turns N`：run 暂停在上限（ask 模式）时自动 `addTurns N` 并在 stderr 记录；不加时 stderr 提示 `sub-bot turns <id> --add N`。`run` 是进程内运行，外部无法延长，ask 模式会等到超时停止——请预先用 `--max-turns` 给够预算。

### 事件、webhook 与日志

```json
{"type":"turn_budget_low","turnsUsed":120,"maxTurns":150,"remaining":30}
{"type":"turn_budget_exhausted","turnsUsed":150,"maxTurns":150,"action":"ask","timeoutSecs":600,"expiresAt":1740000600000}
{"type":"turn_budget_changed","maxTurns":200,"previous":150,"turnsUsed":150,"by":"caller"}
{"type":"turn_budget_resolved","decision":"extended","maxTurns":200,"waitMs":5321}
```

- `turn_budget_low`：已用回合达到 ceil(0.8·maxTurns) 且仍有剩余时发出，每个 run 一次；预算被修改后重新武装。
- `turn_budget_exhausted`：`action` 为 `stop` / `summarize` / `ask`；只有 ask 带 `timeoutSecs` / `expiresAt`（Unix 毫秒）并等待。
- `turn_budget_resolved.decision`：`extended | stopped | timeout | cancelled`。`turn_budget_changed.by`：`caller`（`timeout` 预留）。
- 异步任务 `webhookEvents` 新增 `turn_budget`（`all` 也包含），投递 `task.turn_budget_low` 与 `task.turn_budget_exhausted`，`data` 为事件字段加 `{taskId, sessionId, turnsUrl}`；回调目标对象的 `events` 也可写这两个名字。
- 日志：INFO `turn budget changed`（session_id、max_turns、previous、turns_used、by）、`turn budget low`、`turn budget exhausted`、`turn budget wait resolved`；ask 超时为 WARN `turn budget wait timed out; stopping the run`。

## 用量统计

sub-bot 把每次 LLM 调用里 **provider 已经返回的 token 数** 记在本机，不需要 Anthropic / OpenAI 的 Admin key，也不是账单。能记的才会记：input、output、缓存读写、推理 token，以及时间、`provider/account`、模型、profile、会话 id、调用方 client 名（只有名字，没有 token）、重试次数。被丢弃的重试尝试和失败调用只要当时返回了用量，也会记下来并打上标记。压缩摘要和路由分类调用同样计入。provider 没有返回用量的调用会被跳过，不会写成全 0。

Anthropic 的 `input_tokens` **不含** 缓存读写，所以 `total` = input + output + cacheRead + cacheWrite；cache write 再按 TTL 拆成 `cacheWrite5m` / `cacheWrite1h`（响应里的 `cache_creation.ephemeral_5m_input_tokens` / `ephemeral_1h_input_tokens`）。旧记录只有合计 `cacheWrite`、没有拆分时，按 5 分钟写入计。OpenAI 的 `prompt_tokens` / `input_tokens` **已经包含** cached tokens 和 cache writes，所以 `total` 不再把 cacheRead / cacheWrite 加进去；uncached input = input − cacheRead − cacheWrite。OpenAI 的写入若带 TTL，记为 `cacheWrite30m` / `cacheWrite12h`（官方定价页的 30 分钟 / 12 小时档，不是 Anthropic 的 5 分钟 / 1 小时）。

记录在 `<dataDir>/usage/YYYY-MM-DD.jsonl`，日期按 **本机时区** 切分。追加写入，不经过 `state/` 的独占锁，所以 `serve` 在跑时 `run` / `ask` 也能记。目录权限 0700，文件 0600。

```bash
sub-bot usage                  # 今天，按账号汇总
sub-bot usage --month --by model
sub-bot usage --days 7 --by account,day
sub-bot usage --since 2026-11-01 --until 2026-11-16 --account anthropic/work
sub-bot usage --today --json
sub-bot usage --by model --refresh-prices --json
```

`--today`（默认）、`--month`、`--days N`、`--since` / `--until`（RFC 3339 或 `YYYY-MM-DD`）四选一。`--by` 可重复或逗号分隔：`account`（即 `provider/account`）、`model`、`profile`、`session`、`day`、`caller`。还可以按 `--account`、`--provider`、`--model`、`--profile`、`--session`、`--caller` 过滤。范围内没有记录时退出码仍是 0，总数为 0。命令不修改用量日志、不启动服务、不加载密钥；可能联网下载并缓存的只有公开的价格目录。

HTTP 查询与 CLI `--json` 是同一份对象，需要已有的 Bearer token（任意有效 client 均可，用量是这台机器上的合计）：

```bash
curl -sS 'http://127.0.0.1:7878/v1/usage?by=model' -H 'Authorization: Bearer <token>'
```

stdio RPC 没有对应方法。HTTP 查询只使用服务内存中的价格快照，不会触发下载。

`estCost` 是按**报表生成时**的标准单价计算的美元费用：**估测，不是账单**。历史记录也用同一份快照，不追溯当时的单价，不考虑批量、快速模式、区域价或折扣。命中率 = `cacheRead / (uncached input + cacheRead + cacheWrite)`。有价格的合计还给出 `inputCost`、`outputCost`、`cacheReadCost`、`cacheWriteCost`。某次调用找不到单价，或用到了缺少单价的缓存分项（包括未拆 TTL 的 OpenAI 写入），会计入 `unpricedRequests`；含这种调用的组及总计不输出费用（表格显示 `-`）。

CLI / HTTP JSON 片段（同一个报表可混用不同来源）：

```json
{
  "estimate": {
    "currency": "USD",
    "note": "estimate (估测), not a bill. Uses report-time standard token prices; see sub-bot pricing for rates.",
    "fetchedAt": "2026-11-17T12:00:00Z",
    "cacheStatus": "fresh"
  },
  "groups": [
    {"key": {"model": "gpt-6.2-sol"}, "requests": 1, "priceSource": "models.dev", "priceSources": {"models.dev": 1}, "unpricedRequests": 0, "estCost": 0.002},
    {"key": {"model": "other"}, "requests": 1, "priceSource": "unknown", "priceSources": {"unknown": 1}, "unpricedRequests": 1}
  ],
  "total": {"requests": 2, "priceSource": null, "priceSources": {"models.dev": 1, "unknown": 1}, "unpricedRequests": 1}
}
```

`priceSources` 按请求次数统计 `override` / `models.dev` / `builtin` / `unknown`；混合或无记录时 `priceSource` 为 `null`（空报表的 `priceSources` 为 `{}`）。已匹配价格但无法计费的请求仍保留该来源。`estimate.fetchedAt` 是通过校验的公开目录的 UTC 时间，没有快照则为 `null`；`cacheStatus` 为 `fresh` / `stale` / `missing` / `disabled`，即使每一条都用覆盖价也会反映目录状态。

### 查看和刷新价格目录

```bash
sub-bot pricing                               # 列出可估测的模型（不是 allowedModels）
sub-bot pricing openai/gpt-6.2-sol             # 标准输入 / 输出 / 缓存单价与上下文分档
sub-bot pricing --refresh --json               # 强制尝试刷新；JSON 只写 stdout
```

默认配置（每个字段都可省略）：

```json
{
  "pricing": {
    "enabled": true,
    "source": "models.dev",
    "modelsDevUrl": "https://models.dev/api.json?type=all",
    "refreshHours": 24,
    "models": {}
  }
}
```

缓存为 `<dataDir>/pricing/models-dev.json`，只保存校验过的模型单价，不保存完整目录。两个 CLI 命令在缓存缺失或达到 `refreshHours`（1–8760 小时）时尝试一次短时下载；`serve` 启动时先读本地缓存，后台立即检查，之后每 15 分钟检查一次。请求不携带 API key、Admin key、用量或所查模型。`modelsDevUrl` 可指向绝对 HTTP(S) 镜像 URL，允许查询参数，不允许 URL 内的用户名、密码或片段；更换 URL 后不使用旧镜像的缓存。

下载失效、超时或目录不可用时，继续使用最近一次有效缓存（过期也可用），没有缓存才回退到内置表；估测仍可输出，诊断走 stderr/服务日志。`pricing --refresh` 和 `usage --refresh-prices` 只是跳过新鲜度检查，失败不会使命令失败。要**完全禁用价格目录的联网和缓存读取**，设 `pricing.source: "builtin"`，强制刷新也不会联网，覆盖价仍生效。`pricing.enabled: false` 则隐藏所有估测字段，并禁止 `usage`、HTTP 与服务后台的价格 I/O；显式运行 `pricing` 仍可查看或刷新目录，且遵守 `source`。

### 计价规则和内置价格

单价单位是美元 / 百万 token（USD/MTok）。优先顺序为 **`pricing.models` 覆盖 > models.dev > 内置表**。每层用上游 `provider/model` 键先精确匹配，再尝试去掉末尾的 `-YYYYMMDD`，所以配置里的基础模型仍优先于目录的日期快照行；`-YYYY-MM-DD` 不自动截断。`pricing` JSON 的 `matchedKey` 显示实际命中的键。

目录只采纳 OpenAI / Anthropic 的标准 token 单价。计价按一次调用的 prompt 大小选档，**严格超过** cutoff 才换档，选中的档用于整次调用；Anthropic 的 prompt 要加上缓存读写，OpenAI 的 input 已包含它们。目录的 `cache_write` 仅对应 Anthropic 5m / OpenAI 30m。内置表明确有该模型、该分档的长 TTL 单价，而且所有上下文 cutoff 一致时，才补入内置的 Anthropic 1h / OpenAI 12h **绝对值**；`pricing` 的 `builtinTtlFields` 标出这些字段。不会按比例推导长 TTL，也不会拿长上下文单价当长 TTL 单价。

内置表的大部分行来自 **2026-11-16** 的官方 API 定价页：

- Anthropic：<https://platform.claude.com/docs/en/about-claude/pricing>（`https://www.anthropic.com/pricing` 是 Claude 订阅，不是 API token 价）
  - `claude-fable-5-2`：input 8，5m write 10，1h write 16，cache read 0.20，output 40
  - `claude-fable-5-1`：input 10，5m write 12.50，1h write 20，cache read 0.25，output 50
  - `claude-opus-5-5`：input 4，5m write 5，1h write 8，cache read 0.20，output 20
  - `claude-opus-5-6`：同 `claude-opus-5-5`（models.dev，2026-12-21）
  - `claude-sonnet-5-5`：input 2，5m write 2.50，1h write 4，cache read 0.10，output 10
  - `claude-sonnet-5-6`：同 `claude-sonnet-5-5`（models.dev，2026-12-21）
  - `claude-haiku-5-5`：prompt ≤100,000 时 input 0.10，5m 0.125，1h 0.20，cache read 0.01，output 0.50；**超过** 100,000 时 input 0.50，5m 0.625，1h 1，cache read 0.05，output 2.50（整次请求用高档）
- OpenAI：<https://developers.openai.com/api/docs/pricing>（`https://openai.com/api/pricing` 是商务席位价，不是 API token 价）
  - `gpt-6.1-sol`：短上下文 input 2，cached input 0.10，output 10，30m write 2.50，12h write 5；**超过** 272,000 input tokens 时 input 4，cached 0.20，output 15，30m 5，12h 10
  - `gpt-6-astra`：短上下文 input 10，cached input 1，output 50，30m write 12.50，12h write 25；超过 272,000 时 input 20，cached 2，output 75，30m 25，12h 50

- 新增两行来自 **2026-11-17** 的 models.dev 样本。prompt ≤272,000 / >272,000 的 input、output、cache read、30m write 依次如下；两档均无已知 12h 单价：
  - `gpt-6.2-astra`：`8 / 40 / 0.4 / 10` → `16 / 60 / 0.8 / 20`
  - `gpt-6.2-sol`：`2 / 10 / 0.1 / 2.5` → `4 / 15 / 0.2 / 5`

配置可覆盖或补充一整行（不从较低优先级补字段）。旧 `usageEstimate.pricesUsdPerMillion` 仍会作为覆盖并入，同键由 `pricing.models` 优先；`usageEstimate.enabled` 忽略。

```json
{
  "pricing": {
    "enabled": true,
    "models": {
      "anthropic/claude-opus-5-5": {
        "input": 4.0, "output": 20.0, "cacheRead": 0.20, "cacheWrite5m": 5.0, "cacheWrite1h": 8.0
      }
    }
  }
}
```

## 工具调用审批（toolApproval）

每次执行工具之前按策略判定 **allow / ask / deny**：allow 直接执行；deny 不执行，模型收到错误工具结果 `tool call denied by policy: <reason>` 后继续；ask 暂停这次工具调用，发出 `approval_required` 事件，等调用方批准或拒绝（或超时 / abort）。默认 `"never"`，不配置时行为与以前完全相同。

```json
{
  "toolApproval": "never",
  "profiles": {
    "coder": {
      "workspaceRoots": ["/home/me/code"],
      "toolApproval": {
        "default": "allow",
        "tools": {"bash": "ask", "write": "ask", "edit": "ask", "mcp__*": "ask", "mcp__github__delete_*": "deny"},
        "bash": {
          "allow": ["git status*", "git diff*", "git log*", "ls*", "cargo test*", "cargo build*"],
          "ask": [],
          "deny": ["rm -rf /*", "sudo *", "git push --force*"]
        },
        "timeoutSecs": 300,
        "onTimeout": "deny"
      }
    },
    "careful": {"workspaceRoots": ["/home/me/code"], "toolApproval": "always"}
  },
  "clients": [{"name": "dev-bot", "tokenSha256": "<sha256>", "profiles": ["coder", "careful"]}]
}
```

- **形状**：`"never"`（默认，不审批）| `"always"`（每次工具调用都要审批，超时 300 秒、超时拒绝）| 对象 `{default, tools, bash, timeoutSecs, onTimeout}`。顶层 `toolApproval` 是全局默认，profile 自己的 `toolApproval` 优先（不合并）。
  - `default`：`allow`（默认）| `ask` | `deny`，没有规则命中时使用。
  - `tools`：工具名或 glob（`*` 匹配任意字符）→ `allow|ask|deny`。精确名优先，其次是字面字符最多（最具体）的 glob，同样具体时取最严格的动作。MCP 工具名为 `mcp__<server>__<tool>`，可以写 `mcp__*`、`mcp__github__*`（见「MCP 服务器」）。
  - `bash`：`{allow, ask, deny}` 命令模式，对 bash 的 `command`（trim 并把连续空白折叠成一个空格后）做 glob 匹配，`*` 匹配任意字符（含空格和 `/`），没有 `*` 时要求完全相等。判定顺序 **deny > ask > allow**：任一片段（或整条命令）命中 deny ⇒ deny；否则命中 ask ⇒ ask；否则**每个片段**都命中 allow ⇒ allow；都不满足 ⇒ 回落到 `tools.bash` / `default`（所以 `"tools": {"bash": "deny"}` + `bash.allow` = “只允许这几条命令”）。
  - 片段按 shell 控制符切分：`;` `&&` `||` `|` `&` 换行，以及 `` ` `` `$(` `(` `)`（`2>&1`、`>&2`、`&>` 是重定向，不切）。不解析引号，所以 `git commit -m "a; b"` 会被切开、不会命中 allow（宁可多问）。含命令替换（`` ` `` / `$(` / `<(` / `>(`）的命令**永远不会命中 allow**，但 deny/ask 会检查替换里的片段（`echo $(rm -rf ~)` 命中 `rm -rf *`）。重定向是片段的一部分：`echo *` 也会放行 `echo x > file`，请写更窄的模式。
  - `timeoutSecs`：等待调用方决定的秒数，默认 300，范围 1..=86400；`onTimeout`：`deny`（默认）| `allow`。
  - 这是防误操作的护栏，不是对抗恶意调用方/模型的沙箱（调用方本身是可信的）。
- **校验**：配置加载时校验，错误示例：`toolApproval: unknown mode 'sometimes' (expected "never", "always" or an object)`、``toolApproval: unknown field `defualt`, expected one of `default`, `tools`, `bash`, `timeoutSecs`, `onTimeout` ``、`toolApproval.timeoutSecs must be between 1 and 86400`、``unknown variant `ask`, expected `allow` or `deny` ``（onTimeout）、`toolApproval.tools: invalid tool name or pattern 'rm -rf' (...)`、`toolApproval.bash.deny: patterns must not be empty`。
- **会话级覆盖（只能收紧）**：`POST /v1/sessions` / `/v1/chat` 的 `session` 对象里的 `toolApproval`（同样形状；`rpc` / `run` 使用 profile 策略）与 profile 策略**同时生效、取最严格的判定**（deny > ask > allow），所以会话只能把 `never` 收紧成 `always` 之类，不能放宽 profile 的 ask/deny；超时取两者中较小值，任一层 `onTimeout: deny` 即超时拒绝。原因前缀 `session:` 表示由会话策略触发。非法值 ⇒ 400；放在 `/v1/chat` 顶层 ⇒ 400 提示放进 `"session"`。`GET /v1/profiles` 返回每个 profile 实际生效的 `toolApproval`。
- **只审批存在的工具**：未知工具照常返回 `Tool <name> not found`；allow 不产生任何事件。

### 事件

```json
{"type":"approval_required","callId":"call_1","tool":"bash","args":{"command":"git push"},"reason":"tool 'bash' requires approval (tools rule 'bash')","requestedAt":1740000000000,"expiresAt":1740000300000,"timeoutSecs":300}
{"type":"approval_resolved","callId":"call_1","tool":"bash","decision":"approved","approved":true,"reason":"looks fine","by":"caller","waitMs":5321}
```

- `args` 是完整的工具参数；时间是 Unix 毫秒。
- `approval_resolved.decision`：`approved | denied | timeout | cancelled`；`by`：`caller`（调用方决定）| `policy`（策略 deny，没有先发 `approval_required`，`waitMs: 0`）| `timeout` | `abort`；`approved` 表示工具是否会执行（`onTimeout: allow` 时 `decision: timeout, approved: true`）。
- 给模型的结果：调用方拒绝 ⇒ `tool call denied by user: <reason>`（没给 reason 时为 `no reason given`）；超时拒绝 ⇒ `tool call denied: approval timed out after Ns`；策略拒绝 ⇒ `tool call denied by policy: <reason>`；等待期间 abort ⇒ `aborted while waiting for approval`。被拒绝的调用不执行，也没有 `tool_execution_*` 事件；模型继续下一轮。
- **并行工具调用**：同一轮里的工具都可并行（如 read / ls / clock / http_fetch / 回调工具）时，每个调用各自独立等待审批，调用方可以按任意顺序决定，先批准的先执行；结果仍按模型给出的顺序返回。批次里只要有顺序执行的工具（内置 `write` / `edit` / `bash`），整批按顺序执行，审批也逐个出现（前一个决定并执行完才发下一个 `approval_required`）。
- **abort / 删除会话 / runTimeoutSecs / 同步 chat 超时**：正在等待的审批立即以 `cancelled` 结束，运行正常 settle，不会挂起；之后再决定返回 409。
- **持久化与重启**：等待中的审批不写入会话 JSONL。服务重启（或 `run` 进程退出）后恢复会话时，那次等待审批的工具调用被修复为错误结果 `interrupted: sub-bot restarted before the tool finished`（工具未执行），旧 `callId` 返回 404；恢复的会话按当前 profile 策略和持久化的会话级 `toolApproval` 继续审批，见「会话持久化与恢复」。等待审批期间 `compact` 返回 409。
- 事件出现在会话 SSE（`/v1/sessions/{id}/events`、`/v1/chat` 的 `stream:true`）、RPC stdout 与 `ask --json` 的 NDJSON 中。

### 接口

| 方法和路径 | 说明 |
|---|---|
| `GET /v1/sessions/{id}/approvals` | 等待中的审批 `{"approvals":[{callId, tool, args, reason, requestedAt, expiresAt, timeoutSecs}]}`；会话视图（`GET /v1/sessions/{id}`）也带 `pendingApprovals` |
| `POST /v1/sessions/{id}/approvals/{callId}` | `{"decision":"approve"\|"deny", "reason"?}` ⇒ 200 `{"resolved":true, "callId", "tool", "decision":"approved"\|"denied"}`；未知 callId ⇒ 404 `approval not found`；已决定（含超时、abort）⇒ 409 `approval already resolved`；非 owner / 未知会话 ⇒ 404；请求体非法 ⇒ 400 |

- **同步 `/v1/chat`（非流式）**：请求会一直等到运行结束，期间审批照常挂起。调用方需要另开一个请求批准：用已知 `sessionId` 发 chat 并轮询 `GET /v1/sessions/{id}/approvals`，或改用 `stream:true`（SSE 里有 `approval_required`，会话 ID 在 `X-Session-Id`）/ `async:true`（见下）。注意 chat 的 `timeoutSecs` 仍然计时，超时 abort 会把审批标记为 `cancelled`。
- **异步任务 webhook**：`webhookEvents` 新增 `approval_required`（`all` 也包含），投递事件名 `task.approval_required`，`data` 为 `{taskId, sessionId, callId, tool, args, reason, requestedAt, expiresAt, timeoutSecs, approvalUrl}`，`approvalUrl` 是上面的 POST 路径。回调目标对象的 `events` 也可写 `task.approval_required`。

### RPC

```
← {"type":"approval_required","callId":"call_1","tool":"bash","args":{"command":"git push"},...}
→ {"id":"7","type":"approve","callId":"call_1","decision":"approve","reason":"ok"}
← {"id":"7","type":"response","command":"approve","success":true,"data":{"resolved":true,"callId":"call_1","tool":"bash"}}
```

`decision` 为 `approve | deny`；未知或已决定的 callId ⇒ `success:false`，`error` 为 `approval not found` / `approval already resolved`。`get_state` 带 `pendingApprovals`。

### CLI

- `sub-bot ask`：stderr 是终端且能打开 `/dev/tty`、并且没有 `--json` 时，收到 `approval_required` 会在终端打印工具、原因和参数摘要（bash 显示命令原文，其它工具显示 JSON，最多 2000 字符），提示 `Approve? [y/N]`，答复从 `/dev/tty` 读取（`ask -` 从 stdin 读消息时也一样），只有 `y` / `yes` 算批准，然后 POST 决定。`--json` 只原样输出事件，由调用方处理。非交互且没有 `--json` 时在 stderr 提示如何批准，审批保持等待（按服务端 `onTimeout` 超时）。`--auto-approve` / `--auto-deny`（互斥）自动批准 / 拒绝所有 ask（deny 规则仍然生效），适合脚本；与 `--json` 可同时使用。`--async` 模式没有事件流，会在轮询任务时轮询 `GET /v1/sessions/{id}/approvals`，同样按上述方式处理。
- `sub-bot run`（本地一次性）：交互终端（同上条件，且没有 `--json`）里逐个询问；否则把 ask 当作 deny，在 stderr 打印 `warning: tool <name> requires approval (...); denied because run is non-interactive (use --auto-approve)` 并记 WARN 日志，模型收到 `tool call denied by user: non-interactive run (use --auto-approve)`。`--auto-approve` 自动批准所有 ask。

### 日志与问题上报

- INFO：`approval required`（tool、tool_call_id、reason、timeout_secs）、`approval resolved`（decision、by、approved、wait_ms）、`tool call denied by policy`、HTTP/RPC 的 `approval decision accepted`；DEBUG：`tool call allowed by policy`（reason）与 `approval args`（参数 JSON，截断到 500 字符）。参数原文只在 DEBUG 级别出现。
- WARN：`approval timed out`，并上报一条 warn issue `approval_timeout`（component `tool`、`tool` 字段、details `{toolCallId, approved}`），沿用 issue 的去重窗口，不会刷屏；不会再生成重复的 `log_warn`。拒绝不算工具失败，不产生 `tool_error`。

## MCP 服务器

sub-bot 可以作为 **MCP（Model Context Protocol）客户端**（基于官方 Rust SDK [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)）连接外部 MCP 服务器，把它们的工具按 profile 提供给模型。支持 stdio（子进程）和 streamable HTTP 两种传输；目前只接入 **tools**（不含 resources / prompts / sampling / elicitation / OAuth 登录）。profile 没有 `mcpServers` 时不会有任何 MCP 工具，也不会启动任何 MCP 服务器（向后兼容）。

### 配置

全局 `mcpServers` 是“名字 → 服务器定义”的表；profile 的 `mcpServers` 列出它要用的服务器：

```json
{
  "mcpServers": {
    "fs": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/code"]},
    "github": {
      "url": "https://api.githubcopilot.com/mcp/",
      "headersFromEnv": {"Authorization": "GITHUB_MCP_AUTHORIZATION"},
      "tools": ["get_*", "list_*", "search_*"],
      "callTimeoutSecs": 60
    },
    "internal": {"url": "https://mcp.internal.example/mcp", "headers": {"X-Api-Key": "${INTERNAL_MCP_KEY}"}, "required": true}
  },
  "profiles": {
    "coder": {
      "workspaceRoots": ["/home/me/code"],
      "mcpServers": [
        "fs",
        "internal",
        {"name": "github", "tools": ["get_issue", "search_code"]},
        {"name": "local", "command": "/opt/mcp/my-server", "args": ["--stdio"], "env": {"API_TOKEN": "${MY_TOKEN}"}, "cwd": "mcp-data", "startupTimeoutSecs": 10}
      ],
      "toolApproval": {"tools": {"mcp__*": "ask", "mcp__fs__*": "allow", "mcp__github__get_*": "allow"}}
    },
    "reviewer": {"workspaceRoots": ["/home/me/code"], "tools": ["preset:readonly"]}
  },
  "clients": [{"name": "dev-bot", "tokenSha256": "<sha256>", "profiles": ["coder", "reviewer"]}]
}
```

服务器定义（`command` 与 `url` 二选一）：

| 字段 | 默认 | 说明 |
|---|---|---|
| `command` / `args` | – | stdio：可执行文件（按 `PATH` 查找）与参数，如 `npx -y @modelcontextprotocol/server-filesystem /path` |
| `env` | `{}` | stdio：额外环境变量，值可写 `${VAR}` 引用 sub-bot 自己的环境变量。子进程继承 sub-bot 的环境，但与 `bash` 默认策略一样**剔除内置密钥变量**（各 provider 的 key、`*_FILE`、`SUB_BOT_TOKEN` 等） |
| `cwd` | sub-bot 的 cwd | stdio：工作目录；相对路径相对配置文件目录 |
| `url` | – | streamable HTTP 端点（http/https；不能带 `user:password@`） |
| `headers` | `{}` | HTTP 请求头；值可写 `${VAR}`，如 `"Authorization": "Bearer ${GITHUB_TOKEN}"` |
| `headersFromEnv` | `{}` | 请求头名 → 环境变量名，整个值取自该变量（密钥不必写进配置文件）。`Accept`、`Content-Type`、`Mcp-Session-Id`、`Mcp-Protocol-Version`、`Last-Event-Id` 由传输层管理，不能配置 |
| `enabled` | `true` | `false` ⇒ 不启动、不提供工具 |
| `startupTimeoutSecs` | `30` | 连接超时（spawn / HTTP 握手 + `initialize` + `tools/list` 全部分页），1..=600 |
| `callTimeoutSecs` | `120` | 单次 `tools/call` 超时，1..=3600 |
| `tools` | 全部 | 工具 allow-list：服务器上的原始工具名，支持 `*` 通配 |
| `required` | `false` | `true` ⇒ 启动时连不上则 `serve` / `run` / `rpc` 直接失败；`false` ⇒ 告警并继续（没有它的工具） |

profile `mcpServers` 的每一项：
- `"name"`：引用全局定义；
- `{"name": "x", "tools": [...]}`（没有 `command` / `url`）：引用全局定义，并在服务器 allow-list 之上**再收窄**工具（引用只能设置 `tools`）；
- `{"name": "x", "command": ... | "url": ..., ...}`：内联定义，字段同上。内联名字必须全局唯一（不能与全局定义或其它 profile 的内联定义重名；需要共享时放到全局 `mcpServers`）。

校验（配置加载时）：服务器名必须匹配 `[A-Za-z0-9_-]{1,32}` 且不含 `__`；未知引用、重复、内联撞名、`command`/`url` 同时设置或都没有、URL 非 http/https 或带凭据、非法请求头名、`${...}` 语法错误、超时越界都会报错，例如 `profile 'coder': mcpServers: unknown server 'gh' (define it in the global mcpServers)`、`mcpServers.github: set only one of command (stdio) / url (streamable HTTP)`。`${VAR}` / `headersFromEnv` 引用的环境变量**在连接时**解析：缺失只让该服务器连接失败（`environment variable GITHUB_MCP_AUTHORIZATION (headersFromEnv.Authorization) is not set`）。

只有被某个 profile 引用的服务器才会在 `serve` / `run` / `rpc` 启动时连接；同一服务器被多个 profile 引用时共享一个连接（一个子进程）。

### 工具命名、schema 与结果

- 模型看到的工具名是 `mcp__<server>__<tool>`。provider 要求 `^[a-zA-Z0-9_-]{1,64}$`：原名里的其它字符替换为 `_`（`files.read` ⇒ `mcp__fs__files_read`）；超过 64 字符时截断并加 `_` + 8 位十六进制哈希（原名的 SHA-256，稳定）；清洗后撞名的工具同样加哈希后缀。sub-bot 保存映射，调用时用原名。`GET /v1/mcp` / `mcp list` 里 `name` 是暴露名，`mcpName` 是原名。
- 描述用服务器提供的 `description`（没有时用 `title`，再没有就生成 `MCP tool '<tool>' from server '<server>'`）。`inputSchema` 会清洗成 OpenAI 与 Anthropic 都接受的形状：顶层强制 `type: "object"` 并补 `properties`，去掉顶层 `$schema` 以及两家都拒绝的顶层 `oneOf` / `anyOf` / `allOf` / `not` / `enum` / `const`，`required` 只保留字符串；顶层不是对象的 schema 换成宽松的空对象 schema。嵌套部分原样保留。
- 结果映射：`text` ⇒ 文本；`image` ⇒ Anthropic 会话原样作为图片交给模型，其它 provider（工具结果只支持文本）换成占位文本 `[image: image/png, N bytes]`；`audio` ⇒ `[audio: mime, N bytes]`；嵌入 `resource` ⇒ `[resource: uri]` + 文本内容（二进制只给占位）；`resource_link` ⇒ `[resource link: name <uri>]`；没有 content 时用 `structuredContent` 的 JSON。文本合计最多 50,000 字节（超出附截断提示）。结果 `details` 为 `{mcp: {server, tool}, structuredContent?, truncated?}`。
- `isError: true` ⇒ 工具错误结果（`tool_execution_end.isError: true`），模型继续；JSON-RPC 错误 ⇒ `MCP server '<server>' rejected tool '<tool>': <message> (code N)`。
- 超时 ⇒ `MCP tool '<tool>' on server '<server>' timed out after Ns (callTimeoutSecs)`；会话 abort ⇒ `aborted`。两种情况都会向服务器发送 `notifications/cancelled`。
- 调用方创建会话时的 `tools` 只限制内置工具；若其中写了 `mcp__…` 名字（支持 `*`，如 `["read", "mcp__github__get_*"]`），MCP 工具也只保留匹配的，不属于 profile 服务器的名字 ⇒ 400 `tool '…' is not enabled in profile '…'`。调用方回调工具与 MCP 工具重名 ⇒ 400。
- 会话的 MCP 工具在**创建会话时**快照（只包含当时已连接服务器的工具）；会话恢复时重新按当前状态构建。

### 生命周期、崩溃与重启

- **启动**：`serve` / `run` / `rpc` 启动时并行连接所有被引用的服务器，每个最多 `startupTimeoutSecs`。每个服务器记一条 INFO：传输、连接耗时、`initialize` 返回的服务器名/版本、工具数。stdio 子进程在独立进程组里运行，stderr 逐行以 DEBUG 写入日志（保留最后 20 行，最后 5 行附在错误 / issue 里）。
- **启动失败**：`required: true` ⇒ 启动失败，退出信息为 `required MCP server '<name>' failed to start: <原因>`（`startup_failed` fatal issue，details `{reason: "mcp_server", server}`）；否则 WARN + `mcp_server_failed` issue，继续运行，之后新建会话时若退避时间已过会在后台重试连接。
- **崩溃 / 断线**：stdio 进程退出或 HTTP 连接失败时，进行中的调用返回明确错误，例如 `MCP server 'fs' exited (exit status: 1); restarting`（附 stderr 最后几行）或 `MCP server 'github' connection failed (...); restarting`，并记 WARN + `mcp_server_crashed` issue（空闲时进程退出也会立即上报）。**下一次使用**该服务器的工具时自动重启，退避 1 秒、2 秒、5 秒（之后保持 5 秒），每 5 分钟最多重启 5 次；超过上限 ⇒ `MCP server '<name>' is unavailable: restart limit reached (5 attempts in 5 min); last error: …`，窗口过去后可再次重启。重启失败同样记 `mcp_server_failed`（`phase: "restart"`）。
- **`notifications/tools/list_changed`**：重新拉取工具列表（INFO `MCP tool list changed; refreshed`）；已存在的会话保持创建时的工具快照，之后新建的会话使用新列表。
- **退出**：`serve` 关闭、`run` / `rpc` 结束时关闭连接，向 stdio 子进程的进程组发送 SIGTERM，2 秒后 SIGKILL。
- HTTP 传输：TLS 为 rustls + ring + webpki-roots（不依赖 OpenSSL），不跟随重定向（避免请求头被带到别的主机），连接超时 30 秒。

### 审批

MCP 工具与内置工具一样走 `toolApproval`：`tools` 里可以写 `mcp__*`、`mcp__github__*` 或具体的暴露名（精确名优先于 glob）。默认策略不变：`"never"`（或没有命中规则且 `default: allow`）⇒ 直接执行。例如 `{"tools": {"mcp__*": "ask", "mcp__github__get_*": "allow", "mcp__github__delete_*": "deny"}}`。

### 可见性与诊断

```bash
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:7878/v1/mcp
# {"servers":[{"name":"github","transport":"http","status":"ready","required":false,"serverName":"github-mcp-server","serverVersion":"1.2.0",
#   "connectMs":412,"connectedAt":1767225600000,"restarts":0,"lastError":null,"toolCount":2,
#   "tools":[{"name":"mcp__github__get_issue","mcpName":"get_issue","description":"…"}, …]}],
#  "profiles":{"coder":["fs","internal","github","local"]}}

sub-bot --config sub-bot.json mcp list                    # 连接配置里的全部服务器，打印状态与工具后退出
sub-bot --config sub-bot.json mcp list --profile coder --json   # 只连 coder 引用的服务器；JSON 含清洗后的 inputSchema
```

- `GET /v1/mcp`：调用方可用的 profile 引用的服务器（不含命令行、URL、请求头或环境变量）。`status`：`idle | connecting | ready | failed | crashed | disabled`；`lastError` 已脱敏。
- `GET /v1/profiles`：每个 profile 的 `tools` 追加当前可用的 MCP 工具名，另有 `mcpServers`；`GET /v1/sessions/{id}` 的 `tools` 包含会话的 MCP 工具。
- `sub-bot mcp list [--profile p] [--json]`：不加载 provider key、不发告警；任一服务器连接失败 ⇒ 非零退出码。

### 日志与问题上报

- INFO：`starting MCP servers`、`MCP server connected`（server、transport、connect_ms、server_name、server_version、tools、pid）、`restarting MCP server`、`MCP tool list changed; refreshed`；DEBUG：`MCP server stderr`（每行）、`MCP tool call finished`（elapsed_ms、is_error）、工具名映射、allow-list 过滤；WARN：`MCP server startup failed; continuing without its tools` / `MCP server restart failed; …`、`MCP server crashed; will restart on next use`、`MCP tool call timed out`。
- issue（component `mcp`，warn）：`mcp_server_failed`（details `{server, transport, phase: "startup"|"restart", required}`）、`mcp_server_crashed`（details `{server, transport, reason, stderr}`）；这些 WARN 不会再重复生成 `log_warn`。
- 请求头与 `env` 的值从不写入日志、状态或 issue（展开后的值登记到 issue 脱敏列表）；rmcp 自身的日志（含完整 JSON-RPC 消息、工具参数）被压到 warn，与 hyper / reqwest 一样不受 `RUST_LOG` 影响。

## 工具资源上限

- `bash`：通过 `sh -c` 运行，独立进程组；取消、超时或清理时杀掉整个进程组（含子孙进程）。`timeoutSecs` 默认 120 秒，最多 1800 秒，等待输出管道 EOF 也计入超时。stdout/stderr 各捕获 256 KiB（合计 512 KiB），继续排空超出的输出并报告丢弃字节数；返回文本最多 50,000 字节（另加状态/截断提示）。
- `read`：最多读取 2 MiB，返回文本最多 50,000 字节，超出附截断提示。
- `ls`：最多保留 1000 个目录项并排序，附省略项数。
- `grep`：每行最多 500 字符，`limit` 默认 100 / 最多 1000 条匹配行，`context` 最多 20，返回文本最多 50,000 字节；`find`：`limit` 默认 200 / 最多 5000 条路径，返回文本最多 50,000 字节。均附截断提示，支持取消。
- `http_fetch`：响应体最多读取 2 MiB，返回文本最多 50,000 字节，超出附截断提示；连接超时 15 秒，总超时 60 秒（含响应体读取），支持取消。
- 调用方 `callback`：响应体最多 1 MiB，超出报错；总超时 120 秒（含响应体读取），支持取消。
- MCP 工具：结果文本合计最多 50,000 字节，超出附截断提示；单次调用超时 `callTimeoutSecs`（默认 120 秒），支持取消（发送 `notifications/cancelled`）。

## 安全提示

- 默认只监听 `127.0.0.1`。如果要跨机器访问，请放在带 TLS 的反向代理后面。
- 受管 key 目录（Linux `~/.config/sub-bot/keys`）必须是当前用户所有、权限 0700 的真实目录，key 文件为 0600；`sub-bot keys set` 遇到不满足的已有目录会拒绝写入而不是修改权限。
- MCP stdio 服务器以 sub-bot 的用户权限运行，其启动目录不随会话 `cwd` 变化；只配置可信的服务器，用 `tools` allow-list 与 `toolApproval`（如 `"mcp__*": "ask"`）把关。
- `bash` 可以切换目录并访问服务用户有权限的文件；只对可信 bot 开放。只读场景使用 `preset:readonly`。需要人工把关时用 `toolApproval`（如 `"tools": {"bash": "ask"}` 加 `bash.allow` 白名单）；目录选择策略与审批都不是沙箱。

## 许可证 / License

sub-bot 以下列任一许可证授权，由你选择：

- Apache License, Version 2.0（[LICENSE-APACHE](LICENSE-APACHE) 或 <http://www.apache.org/licenses/LICENSE-2.0>）
- MIT license（[LICENSE-MIT](LICENSE-MIT) 或 <http://opensource.org/licenses/MIT>）

除非你明确声明，否则你有意提交、以纳入本项目的任何贡献（按 Apache-2.0 许可证的定义）都将按上述双许可证授权，不附加任何其它条款或条件。

内嵌的 ripgrep 库 crate（`grep-searcher`、`grep-regex`、`grep-matcher`、`ignore`、`globset`，`MIT OR Unlicense`）等第三方组件的声明见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)。

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
