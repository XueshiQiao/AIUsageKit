# AIUsageKit

[English](README.md) | 中文

取各家 AI 编程工具**订阅真实用量**的 Swift 小包，旁边附一个可以互换的 Rust 实现。每个额度窗口返回**已用百分比**、**重置时间**、**窗口时间已过百分比**，一眼看出是不是用得比时间快。

| 厂商 | 窗口 |
|---|---|
| **Claude**（Claude Code Pro / Max） | 5 小时、每周，套餐有单模型周额度时也一并返回 |
| **Antigravity**（Google） | Gemini 5 小时 / 每周，Claude 与 GPT（「第三方」）5 小时 / 每周，以及档位自带的其他分组（比如单独的 Argon 额度） |
| **Grok**（SuperGrok） | 每周 |

它做三件事：

1. **每家一条安全的取数路径，都通过厂商自己的命令行。** 不碰浏览器 Cookie，不从钥匙串或磁盘读任何人的登录凭证，不弹权限框。凭证刷新留给各家命令行自己。每家为什么这样读、过程中测了什么，见 [docs/investigation-provider-probes.md](docs/investigation-provider-probes.md)。
2. **跨进程共享缓存 + 单飞锁。** 每家的快照和 `flock` 锁放在 `~/Library/Caches/AIUsageKit/v1/<厂商>.json`（不含邮箱）。同一台 Mac 上有多个程序在用 AIUsageKit 时（不管是 Swift 还是 Rust），只有一个会启动命令行，其余的复用快照，或者收到 `DistributedNotificationCenter` 通知。详细日志写在 `~/Library/Caches/AIUsageKit/logs/usage.log`。
3. **把结果整理成统一的 `UsageWindow`。**

没有第三方依赖。（2026 年 12 月之前这个包是 [CodexBar](https://github.com/steipete/CodexBar) 里 `CodexBarCore` 的一层包装，约 40 MB，git 历史里有。）

> 个人项目，原样分享。我在 macOS 26 上配合下面这些命令行在用；各家接口变化时不保证及时跟进。

## 前提

- macOS 14+，Swift 6.2+（Xcode 26+）。Rust 版需要较新的稳定版 Rust，目前只支持 macOS。
- 想读哪家，机器上就要**装好并登录**哪家的命令行：

  | 厂商 | 命令行和问法 | 一般耗时 |
  |---|---|---|
  | `claude` | [Claude Code](https://docs.claude.com/en/docs/claude-code)：往 `claude -p --input-format stream-json` 发一条 `get_usage` 控制请求，关掉 hook、MCP 服务器、工具、技能、自动更新和会话记录扫描。Claude Code 自己的共享读数不到一分钟时，连 claude 都不启动 | 0.2–2 秒 |
  | `antigravity` | [Antigravity CLI](https://antigravity.google)：`agy -p /usage --output-format json`。agy 的状态行文件够新、或者 agy 自上次快照以来一直闲着时，不运行；这两种情况都只认 agy 的当前账号（agy 可以切换 Google 账号，而切换前启动的会话还用旧账号；账号之间只比较邮箱的 SHA-256 摘要，不用邮箱本身） | 约 7 秒 |
  | `grok` | [Grok Build](https://github.com/xai-org/grok-build)：在 `grok agent stdio` 上发 `_x.ai/billing` | 约 3 秒 |

  这几条都不调用模型、不消耗额度；回答里一旦出现模型轮次，就当失败处理。某家命令行没装或没登录，那一家返回错误，其他家不受影响。
- **App 不能开沙盒**：要启动那些命令行。Hardened Runtime 没问题。

> Google 2026-06-18 起不再给个人 / AI Pro / Ultra 账号提供 Gemini CLI 的额度，这类账号的 Gemini 用量只能从 `antigravity` 拿。

## 安装

```swift
// Package.swift
dependencies: [
    .package(url: "https://github.com/XueshiQiao/AIUsageKit.git", branch: "main"),
    // 或者固定某个提交：revision: "<sha>"
    // 或者本地目录：.package(path: "../AIUsageKit")
],
targets: [
    .executableTarget(
        name: "MyApp",
        dependencies: [.product(name: "AIUsageKit", package: "AIUsageKit")]),
]
```

Xcode 里：*File → Add Package Dependencies…*，填上面的地址。

## 用法

```swift
import AIUsageKit

// 取一家。默认超时 60 秒；任一进程 180 秒内写过的快照直接复用。
let usage = try await AIUsage.fetch(.claude)
print(usage.plan ?? "-")                 // "Max"
for w in usage.windows {
    print(w.title,                        // "5-hour"
          w.usedPercent ?? -1,            // 已用 %
          w.elapsedPercent() ?? -1,       // 窗口时间已过 %
          w.resetsAt as Any)              // 下次重置
}

// 同时取几家；一家失败不影响其他家。
let results = await AIUsage.fetchAll([.claude, .antigravity, .grok])
switch results[.grok] {
case let .success(usage): print(usage.windows)
case let .failure(error): print(error.message)
case nil: break
}

// 按稳定 id 取某个窗口
let weekly = usage.window(id: "claude.weekly")
```

### 在 SwiftUI App 里用

- **后台最多 5 分钟取一次，而且只在有人看的时候取。** 取数可能会启动命令行进程，不要频繁轮询。
- **不要为了更新「时间已过」而重新取数。** `elapsedPercent(at:)` 按你传入的时间现算，每 30 秒左右重新算一次就行。
- 窗口过了 `resetsAt`，存着的数字是重置前的：显示 0 %，并触发一次刷新（`isPastReset(at:)`）。
- 取数失败时保留上一次的好数据，只标出错误。界面上显示 `fetchedAt` 的年龄：厂商限制用量查询时会返回上一次的读数，`fetchedAt` 就是那次读数的时间。

```swift
import AIUsageKit
import SwiftUI

@MainActor
final class UsageModel: ObservableObject {
    @Published var usages: [AIProvider: ProviderUsage] = [:]
    @Published var errors: [AIProvider: String] = [:]
    @Published var now = Date()
    private var timer: Timer?
    private var lastFetch: Date?

    init() {
        refresh()
        timer = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.now = Date()
                let due = self.lastFetch.map { self.now.timeIntervalSince($0) > 300 } ?? true
                let justReset = self.usages.values.contains { $0.windows.contains { $0.isPastReset(at: self.now) } }
                if due || justReset { self.refresh() }
            }
        }
    }

    func refresh() {
        lastFetch = Date()
        Task {
            let results = await AIUsage.fetchAll([.claude, .antigravity, .grok])
            for (provider, result) in results {
                switch result {
                case let .success(usage): usages[provider] = usage; errors[provider] = nil
                case let .failure(error): errors[provider] = error.message   // 保留旧数据
                }
            }
        }
    }
}

struct UsageRow: View {
    let window: UsageWindow
    let now: Date

    var body: some View {
        let used = window.isPastReset(at: now) ? 0 : window.usedPercent
        HStack {
            Text(window.title)
            Spacer()
            Text(used.map { "\(Int($0))%" } ?? "–")                        // nil 表示不知道，别显示成 0 %
            Text(window.elapsedPercent(at: now).map { "已过 \(Int($0))%" } ?? "")
        }
    }
}
```

## Rust 版

`rust/` 是一个 crate（`aiusagekit`，外加 `aiusage` 命令），用同样的方式读同样的三家，和 Swift 版共用磁盘上的一切：缓存文件（一个字节都不差）、`flock` 锁、通知和日志。Swift 程序和 Rust 程序同时来问，两边加起来只启动一次命令行，两种先后顺序都实测过。

```rust
use aiusagekit::{fetch, fetch_all, Provider, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT};

let usage = fetch(Provider::Claude, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT)?;
for (provider, result) in fetch_all(&Provider::ALL, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT) { /* … */ }
```

它是同步的（不需要异步运行时），目前只支持 macOS。以后支持 Linux 要改的东西（缓存放在哪里、写完以后怎么通知别的程序）都集中在 `rust/src/platform.rs`。

```bash
cd rust
cargo test                                        # 单元测试
cargo test -- --ignored --nocapture live_         # 对本机的命令行实际跑一次
cargo run --bin aiusage -- --json                 # 参数和输出与 Swift 版 aiusage 相同
```

## 数据结构

`ProviderUsage`

| 字段 | 含义 |
|---|---|
| `provider` | `.claude` / `.antigravity` / `.grok` |
| `plan` | 订阅档位，例如 `Max`、`SuperGrok`、`Google AI Pro`（Antigravity 的只有状态行文件里有） |
| `accountEmail` | 现在总是 `nil`，为了源码兼容保留 |
| `windows` | `[UsageWindow]`，顺序稳定：5 小时在每周前面；Antigravity 按 agy 自己给的顺序 |
| `fetchedAt` | 厂商给出这些数字的时间（Claude 是 Claude Code 那次读数的时间） |
| `source` | 是哪条路径取到的（排查用）：`claude.get-usage`、`claude.cache`、`antigravity.cli`、`antigravity.statusline-file`、`grok.cli` |

`UsageWindow`

| 字段 | 含义 |
|---|---|
| `id` | 稳定标识，见下表。可以存下来（比如「显示哪些窗口」） |
| `title` / `group` | 英文标题 / 分组名（`Gemini`、`Claude/GPT`，Claude 单模型额度是模型名，其余为 `nil`） |
| `kind` | `.session`（5 小时）/ `.weekly` / `.other` |
| `usedPercent` | 0–100。**`nil` 表示厂商没给用量**，不要显示成 0 % |
| `resetsAt` | 下次重置（厂商没给时为 `nil`：Antigravity 对从没用过的分组报 1970 年） |
| `windowSeconds` | 窗口长度（5 小时 = 18000，一周 = 604800） |
| `elapsedPercent(at:)` | `(now − (resetsAt − windowSeconds)) / windowSeconds`，限制在 0–100 |
| `isPastReset(at:)` | 是否已过 `resetsAt` |

所有类型都是 `Codable` 和 `Sendable`。

窗口 id：

| 厂商 | id |
|---|---|
| `claude` | `claude.session`、`claude.weekly`；单模型周额度是 `claude.weekly.<模型>`（例如 `claude.weekly.fable`） |
| `antigravity` | `antigravity.gemini-5h`、`antigravity.gemini-weekly`、`antigravity.3p-5h`、`antigravity.3p-weekly`、`antigravity.argon-weekly`；其他桶是 `antigravity.<桶 id>` |
| `grok` | `grok.weekly` |

## 常见问题

| 现象 | 原因 / 办法 |
|---|---|
| 某家说没登录 / 过期 /「no plan limits」 | 在终端里运行一次它的命令行（`claude`、`agy`、`grok`）重新登录。Claude 要用 claude.ai 订阅登录；API key 或 `setup-token` 登录没有套餐额度可读 |
| 从 Finder / launchd 启动时找不到命令 | 图形界面程序拿到的 `PATH` 很短。包里会补上 `~/.local/bin`、`~/.grok/bin`、`~/.claude/local`、`/opt/homebrew/bin`、`/usr/local/bin`；命令行装在别处时改 `AIUsage.swift` 里的 `environment()`（以及 `rust/src/child.rs`） |
| Claude 的数字看起来是旧的 | Claude Code 的用量接口会限制查询频率，被限制时 Claude Code 返回上一次的读数。`fetchedAt` 就是那次读数的时间 |
| Grok 偶尔失败 | 它的账单请求很快，但负载高时偶尔失败；包里会自动重试一次 |

## 调试命令行

```bash
swift run aiusage                  # 三家都取，表格输出
swift run aiusage claude grok      # 只取指定的
swift run aiusage --fresh          # 强制取一次（仍和此刻也在取的其他程序合并）
swift run aiusage --json           # JSON 输出（含 elapsedPercent）
swift test                         # 单元测试
```

## 加新厂商

1. 在 `Models.swift` 的 `AIProvider` 里加一个 case（Rust 版是 `rust/src/model.rs` 的 `Provider`）。
2. 照着 `ClaudeProbe.swift` / `GrokProbe.swift` / `AntigravityProbe.swift` 写它的读取，Rust 版在 `rust/src/` 写对应的一份。只用把登录留给厂商自己命令行的路径：不碰 Cookie，不读凭证。
3. 在 `AIUsage.swift` 的 `fetchUnbounded` 和 `rust/src/lib.rs` 的 `live_once` 里接上。
4. 用 `swift run aiusage <名字>` 和 `cargo run --bin aiusage -- <名字>` 看真实输出，两边都加单元测试。

## 其他

- 与 Anthropic、Google、xAI、CodexBar 均无关联。`get_usage` 和结构化的用量报告是 Claude Code 里没有公开文档、标着「实验性」的部分；它们变了的话，这个包会报错，而不是给出错误的数字。

## 许可证

[MIT](LICENSE)。
