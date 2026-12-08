# 调查记录：三家用量怎么读，以及 Rust 版的前期调研

起因是 issue #2（想要一个和 Swift 版互通的 Rust 实现）。动手之前先查了两件事：网上有没有现成的 Rust 实现可以用；三家（Claude、Grok、Antigravity）各自最好用什么方式读用量。这份文档记录查过什么、怎么验证的、结论是什么、还剩哪些没验证。被推翻的结论保留并标出，不删。

测试环境：2026-12-01，macOS，claude 2.1.333，grok 1.0.92，agy 1.5.20。

## 1. 有没有现成的 Rust 实现

查了 GitHub 和 crates.io 上用 Rust 写的用量工具（几十个），按源代码（不是 README）读了其中 18 个。

结论：没有能直接依赖的。原因是几乎所有项目读 Claude 和 Grok 的方式都是「拿到用户的登录 token，自己去调接口」，违背本项目「凭证留在各家命令行工具手里」的原则：

- Claude：从钥匙串或 `~/.claude/.credentials.json` 读 token，调 `api.anthropic.com/api/oauth/usage`。fuelcheck-cli、ai-usagebar、CodexBar-Linux 还自己刷新 token，CodexBar-Linux 甚至把刷新后的 token 写回 Claude Code 的凭证文件。
- Grok：读 `~/.grok/auth.json`，直接调 `cli-chat-proxy.grok.com/v1/billing`。

发布在 crates.io 上的（`ai-usagebar`、`quota-core`、`agent-quota-core`）读 Claude 都是这种方式。最守规矩的 `codync-agent` 没有跨进程缓存，而且是个 ACP agent 管理器，要实现它的 `App` trait 才能用。

可以参考写法的（只列 MIT / Apache 许可证的；mjolnir、waku、super-desktop 是 GPL-3.0，只能看不能抄；coding_agent_usage_tracker 的许可证附加条款把 Anthropic 列为受限方，也不抄）：

| 内容 | 参考 |
|---|---|
| Claude 的 `get_usage` 控制请求 | jazzenchen/agent-hud-open、designfuchen/ClaudeDock |
| Claude 的 `claude -p /usage` | leepokai/codync-agent |
| Grok 的 `_x.ai/billing` | sstraus/tuicommander |
| agy 的 `-p /usage` 和防止弹出登录 | hemsoft-dev/codexbar（`gemini_coding.rs`）、reqhiem/trayci |
| 每个服务一个 `.json` 加一个 `.lock` 的缓存 | nguyenphutrong/quotio（`cache.rs`） |

## 2. Claude

### 2.1 三种读法的实测对比

都在同一台机器上测，会话记录 `~/.claude/projects` 有 4.8 GB。

| 读法 | 耗时 | CPU 时间 | 内存峰值 |
|---|---|---|---|
| 隐藏的伪终端里跑 `claude`，解析 `/usage` 屏幕（Swift 版现在的做法，来自 CodexBarCore） | 约 10 秒 | 未测 | 未测 |
| `claude -p /usage --output-format stream-json ...` | 1.8 秒 | 约 1.0 秒 | 280 MB |
| `get_usage` 控制请求，跳过能跳过的东西，不跳过 behaviors 统计 | 0.57 秒 | 约 0.75 秒 | 242 MB |
| 同上，再加 `skip_behaviors: true` | 0.16 秒（缓存新鲜）到 1.8 秒（要联网） | 0.2 到 0.45 秒 | 194 到 234 MB |

三种读法都确认没有调用模型：模型字段是 `<synthetic>`，`num_turns` 为 0，`total_cost_usd` 为 0。

「behaviors 统计」是 `/usage` 结果里「What's contributing to your usage」那一段。claude 程序里的说明是它会「读最近 7 天动过的每一份会话记录」，所以聊天记录多的用户成本会很高（CodexBar #2916 报告过每次启动读盘约 118 MB）。`/usage` 命令没有参数能跳过这一段，只有 `get_usage` 控制请求的 `skip_behaviors: true` 能跳过。实测跳过后 CPU 时间从 0.75 秒降到 0.2 秒左右。

### 2.2 选定的读法

往 claude 的标准输入写一行：

```json
{"type":"control_request","request_id":"q","request":{"subtype":"get_usage","skip_behaviors":true}}
```

`get_usage` 的来历：Claude Code 公开的更新日志里没有它。claude 程序里对它的说明是「Requests the structured /usage data: session cost/usage totals plus claude.ai plan rate-limit utilization when available. Experimental — the response shape may change.」；`skip_behaviors` 标为 `@internal`，与能力标记 `get_usage_detached_v1` 绑定（没有这个标记的旧版 claude 可能忽略它）。最早的外部证据是 arij 项目在 2026-08-18 用 claude 2.1.221 实测过。用它的项目：jazzenchen/agent-hud-open（约 1050 星）、designfuchen/ClaudeDock（39 星）、Orolol/arij；用 `claude -p /usage` 的：anneschuth/claude-threads（48 星）、sunholo-data/ailang（39 星）及若干个位数星的项目（2026-12-01 统计）。

命令行：

```
claude -p --input-format stream-json --output-format stream-json --verbose
       --no-session-persistence --strict-mcp-config --mcp-config '{"mcpServers":{}}'
       --tools "" --disable-slash-commands --setting-sources user --max-turns 1
       --settings '{"disableAllHooks":true,"env":{"ANTHROPIC_API_KEY":"","ANTHROPIC_AUTH_TOKEN":"","ANTHROPIC_BASE_URL":"","CLAUDE_CODE_USE_BEDROCK":"","CLAUDE_CODE_USE_VERTEX":"","CLAUDE_CODE_USE_FOUNDRY":""}}'
```

环境变量（都设为 1）：`DISABLE_AUTOUPDATER`、`DISABLE_UPDATES`、`DISABLE_TELEMETRY`、`DISABLE_ERROR_REPORTING`、`CLAUDE_CODE_DISABLE_AUTO_MEMORY`、`CLAUDE_CODE_DISABLE_CLAUDE_MDS`、`CLAUDE_CODE_DISABLE_BUNDLED_SKILLS`、`CLAUDE_CODE_DISABLE_TERMINAL_TITLE`、`DISABLE_INSTALLATION_CHECKS`、`CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING`、`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS`、`CLAUDE_CODE_DISABLE_CRON`、`CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS`、`CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES`、`CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS`。

每一项的理由：

- `disableAllHooks`：不加时，用户配置的 SessionStart hook 会跟着跑一次（实测）。
- 清空 `ANTHROPIC_*` 等变量：被改走 API 计费时，`/usage` 报告的是 token 花费而不是套餐额度（codync-agent 的注释）。
- `--strict-mcp-config` 加空配置：不启动用户配置的任何 MCP 服务器。
- `--tools ""`、`--max-turns 1`：万一请求被当成消息发给模型，也没有工具可用、最多一轮。
- `CLAUDE_CODE_DISABLE_AUTO_MEMORY` 等：不加时会在 `~/.claude/projects/` 下按当前文件夹建一个目录（里面一个空的 `memory` 文件夹）；全部加上后实测不再建目录。
- `DISABLE_AUTOUPDATER`：CodexBar 也这样做，探测时不能去更新用户的 claude。
- 标准输入只写一行，写完关闭；在一个固定的空文件夹里运行，免得读到某个工程的 `.claude/` 和 `.mcp.json`。

### 2.3 不能加的开关

- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`：**会读到旧数据**。实测：加了它以后，claude 不再去 Anthropic 取新数据，只返回本地缓存；缓存超过约 60 秒时，回答里缺少整理好的 `limits` 字段，缓存的取回时间也不更新。
- ~~`DISABLE_TELEMETRY`：为稳妥不加。~~ **已推翻，要加。** 网上调研说它也会关掉 claude 内部的功能开关，2.1.283 曾因为关了遥测而藏掉 Fable 那一行周额度。于是专门等 claude 的缓存过期、让它带着这个开关联网取新数据，连测三次：两次确认是新取的（缓存取回时间归零），Fable 那一行在 `model_scoped` 和 `limits` 里都在。用户决定加上（2026-12-01）。
- `--bare`：它根本不读 OAuth 登录，读不到额度（arij 的注释，官方文档）。

### 2.4 claude 自己的额度缓存

claude 把取回的额度存在 `~/.claude.json` 的 `cachedUsageUtilization` 里，字段有 `fetchedAtMs`、`accountUuid`、`utilization`。同一台机器上的所有 claude 进程共用它，约 60 秒内算新鲜（2.1.275 起）。实测：

- 缓存新鲜时，`get_usage` 直接用缓存回答，0.16 秒，不联网。
- 缓存过期时，`get_usage` 去取一次新数据，约 0.9 到 1.8 秒，并写回缓存。
- 用户开着的 Claude 会话会经常刷新它，所以经常能直接命中。
- **claude 没取到新数据时不会说。** 实测（同一天问了很多次之后）：缓存已过期 71 秒，`get_usage` 却没有去取新数据（取回时间没变），直接返回旧缓存；返回里没有任何表示「旧数据」或「被拒绝」的字段，和正常返回相比只是少了 `limits`。所以判断数据新旧只能靠 `~/.claude.json` 里的 `fetchedAtMs`（同时核对 `accountUuid` 是当前账号），不能靠返回内容。先读这份缓存，若 60 秒内刚有人取过，连 claude 都不必启动。

### 2.5 只能读哪些字段

`get_usage` 返回的 `rate_limits` 里有三十多个字段，大部分是代号一样的内部字段（`amber_cistern`、`tangelo` 等），随时会变。能用的：

- `five_hour`、`seven_day`：`utilization`（百分比）和 `resets_at`。
- `model_scoped`：按模型的周额度，`display_name`、`utilization`、`resets_at`。
- `limits`：整理好的数组，**但不总是有**：同一份缓存数据，有时带有时不带（见 2.3），不能依赖。

### 2.6 已知风险和对策（网上调研）

1. **数据旧了却看起来是新的。** `/api/oauth/usage` 被限流（HTTP 429）的情况很常见，有时持续几个小时（anthropics/claude-code #31637、#31021、#30930）。claude 被限流时会返回上一次的数据，报告里没有字段说明数据是什么时候的。对策：用 `cachedUsageUtilization.fetchedAtMs` 判断数据年龄；在界面上显示数据年龄；被限流时退避。
2. **格式会变。** `usage_report` 在官方文档里标为实验性；`get_usage` 不在公开文档里，claude 程序里也标着实验性；文档还说 `--bare` 将来会成为 `-p` 的默认值，那样就读不到登录了。对策：读不到就显示「没有数据」，绝不显示 0%；保留解析文字报告的后备。
3. **意外调用了模型。** 2.1.274 起，`-p` 模式下不认识的 `/名字` 会被当成普通消息发给模型。对策：每次检查结果里没有模型轮次，一旦有就停用并报告；`--tools ""` 和 `--max-turns 1`。
4. **把用户的交互会话登出。** 多个 claude 进程同时刷新 token 曾导致登出（#24317、#43392，已修）；不同版本的长时间进程共用一个钥匙串项、大约每周被撤销一次登录（#101649，未关）。对策：总是运行用户自己的那个 claude，不自带、不固定版本；超时要宽（至少 60 秒），停止时用 SIGTERM，不在中途 SIGKILL；自己绝不读、绝不刷新 token。
5. **每次运行的开销。** claude 程序约 280 到 400 MB。对策：用 `get_usage` 加 `skip_behaviors`；最多 5 分钟一次；同一台机器上同一时间只跑一个探测。
6. **并发写 `~/.claude.json`。** 每次取新数据都会写一次这个文件。历史上有过并发写坏文件的问题（#29217、#40226、#64600，2.1.259 到 2.1.332 陆续修复；#78439 未关）。2.1.332 以后风险低，但没有理由比 5 分钟更频繁。
7. **服务条款。** 官方说明允许用户用自己的订阅登录未修改的 Claude Code；不调用模型、按人的频率读，风险低。没有找到因为读用量而被警告或封号的报告。

### 2.7 CodexBar 现在怎么做

CodexBar 最新版（v0.85.0，2026-11-21）仍然用伪终端跑 claude 解析 `/usage` 屏幕，没有改用 `-p` 或 `get_usage`。它有两道防护：`/usage` 背后的接口被限流时 5 分钟内不再问（`ClaudeCLIRateLimitGate`）；后台刷新时 15 分钟内最多启动一次 claude（`ClaudeCLIUsageSpawnThrottle`，理由是 claude 程序约 280 MB）。

## 3. Grok

和 Swift 版现在的做法相同（CodexBarCore 的 `GrokRPCClient.swift`）：启动 `grok agent stdio`，往它的标准输入写两行 JSON-RPC：`initialize`，然后 `_x.ai/billing`。去 xAI 查账单的网络请求是 grok 自己用它自己的登录发的。实测 3 到 4 秒，返回 `creditUsagePercent`、周期起止时间、套餐名。

- 方法名必须带下划线：`x.ai/billing` 返回 `Method not found`（实测）。ai-usagebar 说新版 grok 去掉了账单扩展，其实是它把方法名写错了。
- grok 启动时会通报它配置的 MCP 服务器；测试后确认没有留下进程。

## 4. Antigravity

### 4.1 Swift 版现在的读法

```
第 1 步（AIUsageKit）：agy 状态行刚写过 /tmp/agy_statusline_input.json，够新就直接用
第 2 步（AIUsageKit）：agy 一直闲着、额度不可能变，就复用缓存
第 3 步（CodexBarCore，按顺序试）：
    桌面 app 内置的本地服务
    已经在运行的 agy 的本地服务
    在后台启动一个 agy，等它的本地服务起来再问（闲置 3 分钟后退出）
    以上都失败：agy -p /usage --output-format json
```

### 4.2 本地服务要口令，拿不到

agy 1.2.2（2026 年 9 月）起，本地服务的所有端口都要求 CSRF 口令（CodexBar issue #3586，有人用 1.2.1 和 1.2.2 对比验证过）。CodexBar 的代码至今假设 agy 命令行的服务不要口令，所以第 3 步前三种都会被拒绝，最后实际拿到数据的是 `agy -p /usage`。日志佐证：真正启动 agy 的读取每次 6.4 到 7.4 秒，和直接跑 `agy -p /usage` 一样。CodexBar 维护者明确决定不去绕过口令，改用 `agy -p /usage`。桌面 app 的本地服务现在也读不到（CodexBar issue #5164）。

本次的试验，全部失败：

- 不带口令问正在运行的 agy：`missing CSRF token`。
- 启动 agy 时用环境变量 `ANTIGRAVITY_CSRF_TOKEN` 塞一个自己定的口令，再用它去问：`invalid CSRF token`。agy 不读这个变量，口令是它启动时自己生成的。
- 这个变量是 agy 交给它的部分子程序的（程序里的示例是 `curl -H "x-antigravity-csrf-token: $ANTIGRAVITY_CSRF_TOKEN"`），但交给 MCP 服务器的只是原样继承的环境（测试时就是我们塞进去的那个），状态行脚本则什么都拿不到（用 `--settings` 临时换成记录环境变量名的脚本，agy 调用了 9 次，都没有口令和服务地址）。
- agy 程序里有一个写「发现文件」的函数（内容含端口和口令），但 `agy --help` 里没有能让它写出这个文件的参数。
- agy 不开源：官方仓库 `google-antigravity/antigravity-cli` 只有说明、更新日志和示例。同组织下开源的 Python SDK 自带一个独立的 `localharness` 程序，不连 agy，帮不上忙。

### 4.3 `agy -p /usage`

```
AGY_CLI_DISABLE_AUTO_UPDATE=true AGY_CLI_NONINTERACTIVE_HEADLESS=true AGY_CLI_INTERACTIVE_HEADLESS=false \
  agy --log-file <文件> -p /usage --output-format json --print-timeout 25s
```

- 约 7 秒；`num_turns` 为 0，token 为 0。结构是 `command.data.groups[].buckets[]`，每个 bucket 有 `id`、`window`、`remaining_fraction`、`reset_time`。
- 它每次都会在内部冷启动一个完整的 language server，问完再关掉（agy 日志）。
- 它每次都会写 agy 自己的对话数据库 `~/.gemini/antigravity-cli/conversation_summaries.db`，在运行到第 6 秒左右（三次实测）。曾怀疑这会让第 2 步把自己的读取误当成用户在用 agy、形成循环；核对后不会，因为写库发生在 agy 退出之前，早于缓存的保存时间。
- 「Claude 与 GPT」那组没用过时，重置时间是 1970 年，要当成「没有重置时间」（issue #3）。

### 4.4 Swift 版启动 agy 的次数（日志 2026-11-07 到 12-01）

- 因为「重置时间已过」启动：569 次，几乎全在 11-26 到 11-30，每天 100 多次。原因是 issue #3 的 1970 年重置时间，11-30 晚上修好后没有再出现。
- 因为「agy 对话记录有变化，而状态行文件超过 5 分钟没更新」启动：118 次，每天 5 到 30 次。
- 其他（闲置满 1 小时、强制刷新）：26 次。
- 第 1 步命中 190 次，第 2 步命中 435 次，这两步都不启动进程。

### 4.5 直接调 API（未采用）

唯一的方式：拿 agy 的 Google 登录 token，调 `daily-cloudcode-pa.googleapis.com` 的 `retrieveUserQuotaSummary`（不带 daily 的主机对个人账号会返回错误的免费档数据）。这正是 `agy -p /usage` 内部调的接口。各项目拿 token 的方式见第 1 节。需要读 agy 存在钥匙串里的 token，可能弹授权框，违背凭证原则；未测试。

### 4.6 决定（2026-12-01，暂定）

Antigravity 只保留第 1、2 步的门控，需要时运行 `agy -p /usage`；不做本地服务那几步，不直接调 API。

### 4.7 改用官方的 `agy usage`（2026-12-03，agy 1.5.22 实测）

agy 有了官方的额度命令 `agy usage`，`--json` 是 `--output-format json` 的简写。第 3 步从 `agy -p /usage` 改成：

```
AGY_CLI_DISABLE_AUTO_UPDATE=true AGY_CLI_NONINTERACTIVE_HEADLESS=true AGY_CLI_INTERACTIVE_HEADLESS=false \
  agy --log-file <文件> --print-timeout 18s usage --json
```

- 输出的 JSON 和 `-p /usage` 一字不差：status、num_turns（0）、command.name、每个桶的 id、window、remaining_fraction、reset_time 都相同，所有字段的路径也相同。解析代码没有改。
- `--log-file` 和 `--print-timeout` 是 agy 本身的参数，必须写在 `usage` 前面。写在后面时 agy 报 `flags provided but not defined: -log-file` 并以退出码 2 结束。
- 写在前面的 `--log-file` 照样会写出 `applyAuthResult` 那一行，所以判断这次读数属于哪个账号的办法不用改。
- `--print-timeout` 写在前面会被接受，但没有测过慢的情况，不知道它对 `usage` 起不起作用。不起作用也不要紧：库自己有截止时间，到时会停掉 agy。
- 耗时：`agy usage` 两次分别是 5.5 秒、5.7 秒，`-p /usage` 一次是 6.1 秒，次数太少，不能说哪个更快。
- 它和 `-p /usage` 一样会写 `conversation_summaries.db`，所以 4.3 节「不会让第 2 步误以为用户在用 agy」的分析照样成立。
- 没登录时（拿一个空目录当 HOME 来模拟）：1.2 秒就以退出码 1 结束，stdout 是空的，stderr 是 `Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.`；`--log-file` 写的日志里没有能用来判断没登录的话。原来判断没登录用的 `authentication required` 不会出现，所以把 `please sign in` 也算作没登录，两句都保留。
- 那句话打印完 agy 马上退出，读取的代码必须在子进程退出后接着把 stderr 读完，否则会漏掉这句话，报成「agy gave no usage report」。Rust 版原来就有这个问题：去掉补读的代码后，假 agy 的测试每次都失败。Swift 版原来每一轮同时检查 stdout 和 stderr，真实的 agy 碰不上；为了防「stdout 先关、过一会儿才写 stderr」的程序，也加了补读（最多 1 秒）。两边的测试都用一个先关 stdout、0.2 秒后才写那句话的假 agy，去掉补读的代码就失败。

### 4.8 去掉两道不启动 agy 的门控（2026-12-08，机主决定）

**现象**：手机上的用量显示「51m ago」。Claude 和 Grok 的数字是两分钟前读的，Antigravity 的停在 16:11；手机标题显示的是几家里最旧的时间。

**原因**：从 16:11 到 17:04，每 5 分钟一次的刷新都被第 2 步门控拦下（日志里是 `IDLE_REUSE action=skip_agy cacheAge=3116s`）：这台 Mac 上的 agy 对话记录没变过，门控就认为额度不会变，复用快照，而且按设计不更新快照的时间。于是数字其实核对过，看起来却像没在刷新。另外这道门控只看这台 Mac 上的 agy，同一个账号在别的机器上用掉的额度，它看不出来。

**决定**：两道门控都是读 agy 又慢又不可靠的时候留下的（见 4.2）。有了 agy 自己的 `agy usage`（4.7）以后，它们只会让数字变旧，所以第 1 步（状态行文件）和第 2 步（闲置复用）都去掉。缓存超过调用方给的 `maxAge` 就运行一次 `agy usage --json`，大约 6 秒，不开始对话。调用方最多每 5 分钟问一次，而且只在有人看着的时候问，机主接受这个代价。为当前账号服务的那套判断（读 agy 日志找最近一次登录）只有这两道门控在用，一起去掉；读数属于哪个账号仍然从我们给 agy 的 `--log-file` 里读出来，记在快照上。`agy usage` 的结果里没有套餐名称，所以 Antigravity 不再有 `plan`。

## 5. 已决定的事

- Swift 版的 Claude 改为 `get_usage` 控制请求（见 2.2），不再用伪终端（用户 2026-12-01 同意改 Claude；`get_usage` 的具体参数是之后测出来的）。

## 6. 实施计划（用户 2026-12-01 确认）

三家的读法 Swift 和 Rust 完全一样：Claude 见 2.2（前面加「先看 claude 自己的缓存」），Grok 见第 3 节，Antigravity 是第 1、2 步门控加 `agy -p /usage`（4.6）。

- Rust 代码放在本仓库的 `rust/` 文件夹，库加 `aiusage` 命令。
- 两份实现（Swift 给 Mac app，Rust 给 attache-cli 和 TUI）。缓存文件格式、flock 锁、`me.xueshi.AIUsageKit.didUpdate` 通知、日志格式必须一致，用交叉测试保证。
- 用 Rust 写是为了以后能支持 Linux，现在只支持 macOS（用户 2026-12-01）。以后支持 Linux 时要换的只有缓存位置和「写完后通知别的程序」这两处，所以 Rust 版把这两处放在单独的模块里；三家的读法不用改。

步骤：

1. Swift 版改 Claude（`get_usage`），窗口编号不变。
2. Rust 版的跨进程层：缓存、锁、通知、日志。交叉测试 Rust 写 Swift 读、Swift 写 Rust 读、两边抢锁只启动一次。
3. Rust 版的三家读法。
4. Rust 版的 `aiusage` 命令，参数和 JSON 输出与 Swift 版一致。
5. Swift 版也去掉 CodexBarCore：Antigravity 和 Grok 换成和 Rust 一样的写法。
6. 接入 Attaché：TUI 和 attache-cli 直接用 Rust 库。

### 实施结果（2026-12-01）

第 1 到第 5 步完成；第 6 步（接入 Attaché）还没做。

- Swift 版：Claude、Grok、Antigravity 都换成自己的读取（`ClaudeProbe` / `GrokProbe` / `AntigravityProbe`），子进程用 `Subprocess`（`posix_spawn`，每个子进程自成一组，超时整组停掉）。CodexBarCore 依赖和 `UsageMapping.swift` 删除。`aiusage` 的 release 二进制从 41.4 MB 降到 0.6 MB。测试 30 个全部通过。
- Rust 版：`rust/`，库 `aiusagekit` 加 `aiusage` 命令，release 二进制 1.0 MB。单元测试 20 个，另有 3 个手动运行的真实测试（`cargo test -- --ignored live_`）。clippy 无警告。
- 交叉测试（真实运行，`~/Library/Caches/AIUsageKit` 本身）：
  - Rust 写的缓存文件和 Swift 写的逐字节相同格式；Swift 读 Rust 写的（`CACHE_HIT fetchedBy=<Rust 进程>`），Rust 读 Swift 写的，都直接命中。
  - 两边同时 `--fresh grok`，两种先后顺序各测一次：都只启动一次 grok，后到的一方 `CACHE_HIT_AFTER_WAIT reason=peer_just_updated`，用的是对方写的文件。
  - Rust 发出的 `me.xueshi.AIUsageKit.didUpdate` 通知，Swift 的 `DistributedNotificationCenter` 监听程序收到了。
  - 故意让 Antigravity 2 秒超时：两边都没有留下 agy 或 language server 进程。Swift 2.1 秒返回（停进程在后台），Rust 4.0 秒返回（agy 2 秒内没响应 SIGTERM，等满 2 秒后 SIGKILL）。
- 实测耗时：Claude 1.0 秒（启动 claude）或 5 毫秒（直接用 claude 自己的缓存）；Grok 2.6 到 4.7 秒；Antigravity 7.0 到 7.3 秒。

### ~~未解决的现象~~ 已查明：agy 报过两套 Gemini 额度，是两个账号

**原因（2026-12-01 查明）**：机主登录过两个 Google 账号并切换过；agy 切换账号只影响之后新启动的 agy，已经在运行的会话还用旧账号。agy 每次运行都在日志里写 `applyAuthResult: email=…`，按这一行比对（只比摘要）：09:27 读到 65% 的那次 `agy -p` 用的是另一个账号，之后的运行和状态行用的是同一个；`~/.gemini/antigravity-cli/log/` 里每 5 分钟一份的 CodexBarCore 时代日志，账号也在两者之间交替。下面「同一个账号，已核对」的说法是错的：那次核对用的是 `~/.gemini/google_accounts.json`，它是 Gemini CLI 的文件（最后修改于 6 月 2 日），agy 不用它。

**修法**：账号用标识表示（小写邮箱 SHA-256 的前 16 位十六进制，机主要求不拿邮箱当标识；agy 没有别的账号 ID）。「当前账号」取 agy 最近两天修改过的日志（最多 8 份）里时间最新的那行 `applyAuthResult`。第 1 步门控只用当前账号的状态行（否则 `other_account`）；第 2 步门控只复用当前账号的快照（否则 `account_switched`，快照没有标识则 `account_unknown`）；`agy -p` 的读数从它自己的 `--log-file` 取账号，标识存进缓存记录的可选字段 `accountTag`。找不到当前账号时按原规则走。Swift `AgyAccount.swift`、Rust `antigravity.rs`，两边测试都用同一个标准值核对摘要。

原来的记录：

2026-12-01 12:11 到 12:16，`agy -p /usage` 报的是「5 小时剩 92%、04:30:04 重置；每周剩 35%、12-03 22:00:40 重置」；同一时间 agy 状态行文件（同一个账号，已核对）是「5 小时剩 65%、04:35:41 重置；每周剩 70%、12-07 13:35:41 重置」。12:30 以后再运行，`agy -p` 在受信任和不受信任的文件夹里都报出和状态行一致的数字。09:23 到 09:33 旧的 CodexBarCore 读法也报过 65% 那一套，所以不是这次改动引起的。agy 的文件夹里没有找到额度缓存文件，是 agy 内部缓存还是服务器返回，没有查清。第 1 步门控优先用状态行文件，平时受影响有限。

## 7. 还没验证的事

- `get_usage` 在 claude 被限流时返回什么、要多久才恢复。
- Grok 在没有登录时的表现（只看过参考代码，没有实测）。agy 的见 4.7 节，已实测。
- `--setting-sources user` 仍会加载用户设置里启用的插件，加载插件本身的开销没有单独测。
