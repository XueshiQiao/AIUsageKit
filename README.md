# AIUsageKit

English | [中文](README.zh-CN.md)

A small Swift package — with an interchangeable Rust crate beside it — that reads the **real subscription usage** of your AI coding tools. For every quota window it returns the **used percentage**, the **reset time**, and **how much of the window has elapsed**, so you can tell at a glance whether you are burning quota faster than time passes.

| Provider | Windows |
|---|---|
| **Claude** (Claude Code Pro / Max) | 5-hour, weekly, plus model-scoped weekly limits when your plan has them |
| **Antigravity** (Google) | Gemini 5-hour / weekly, Claude & GPT ("third-party") 5-hour / weekly, plus any extra group your tier has (e.g. a separate Argon quota) |
| **Grok** (SuperGrok) | weekly |

What it does:

1. **One safe data path per provider, through the provider's own CLI.** No browser cookies, no reading anyone's login token from the Keychain or disk, no permission prompts. Token refresh stays with each CLI. Why each path is the one it is — and what was measured along the way — is in [docs/investigation-provider-probes.md](docs/investigation-provider-probes.md).
2. **A cross-process cache with single-flight locks.** Per-provider snapshots and `flock` locks live in `~/Library/Caches/AIUsageKit/v1/<provider>.json` (no e-mail in them). When several programs on the same Mac use AIUsageKit — Swift or Rust — only one starts the CLI; the others reuse the snapshot or hear a `DistributedNotificationCenter` update. Detailed logs go to `~/Library/Caches/AIUsageKit/logs/usage.log`.
3. **Normalizes the result** into one simple `UsageWindow` type.

No third-party dependencies. (Until December 2026 this package wrapped `CodexBarCore` from [CodexBar](https://github.com/steipete/CodexBar), about 40 MB; git history has it.)

> Personal project, shared as-is. It works for me on macOS 26 with the CLIs listed below; no promise of support or prompt updates when providers change.

## Requirements

- macOS 14+, Swift 6.2+ (Xcode 26+). The Rust crate needs a recent stable Rust; macOS only for now.
- The provider CLIs you want to read must be **installed and signed in** on the machine:

  | Provider | CLI and how it is asked | Typical duration |
  |---|---|---|
  | `claude` | [Claude Code](https://docs.claude.com/en/docs/claude-code) — a `get_usage` control request to `claude -p --input-format stream-json`, with hooks, MCP servers, tools, skills, updates and the transcript scan turned off. Skipped entirely when Claude Code's own shared reading is under a minute old | 0.2–2 s |
  | `antigravity` | [Antigravity CLI](https://antigravity.google) — `agy -p /usage --output-format json`. Skipped when agy's status-line file is fresh, or when agy has been idle since the last snapshot — in both cases only for agy's current account (agy can switch Google accounts while older sessions keep the old one; accounts are compared by a SHA-256 digest of the e-mail, never the e-mail) | ~7 s |
  | `grok` | [Grok Build](https://github.com/xai-org/grok-build) — `_x.ai/billing` over `grok agent stdio` | ~3 s |

  None of these runs a model turn or spends quota; a reply that shows a model turn is treated as a failure. A provider whose CLI is missing or signed out returns an error; the others are unaffected.
- **Your app must not be sandboxed** — it needs to launch those CLIs. Hardened Runtime is fine.

> Google stopped serving Gemini CLI quota for individual / AI Pro / Ultra accounts on 2026-06-18, so for those accounts Gemini usage is only available through `antigravity`.

## Installation

```swift
// Package.swift
dependencies: [
    .package(url: "https://github.com/XueshiQiao/AIUsageKit.git", branch: "main"),
    // or pin a commit:  revision: "<sha>"
    // or a local checkout:  .package(path: "../AIUsageKit")
],
targets: [
    .executableTarget(
        name: "MyApp",
        dependencies: [.product(name: "AIUsageKit", package: "AIUsageKit")]),
]
```

In Xcode: *File → Add Package Dependencies…* and enter the URL.

## Usage

```swift
import AIUsageKit

// One provider. 60 s timeout by default; reuses a snapshot any process wrote in the last 180 s.
let usage = try await AIUsage.fetch(.claude)
print(usage.plan ?? "-")                 // "Max"
for w in usage.windows {
    print(w.title,                        // "5-hour"
          w.usedPercent ?? -1,            // used %
          w.elapsedPercent() ?? -1,       // % of the window already elapsed
          w.resetsAt as Any)              // next reset
}

// Several providers concurrently; one failing doesn't affect the others.
let results = await AIUsage.fetchAll([.claude, .antigravity, .grok])
switch results[.grok] {
case let .success(usage): print(usage.windows)
case let .failure(error): print(error.message)
case nil: break
}

// A specific window by its stable id
let weekly = usage.window(id: "claude.weekly")
```

### In a SwiftUI app

- **Fetch in the background every ~5 minutes at most, and only while someone is looking.** A fetch may start CLI processes; don't poll aggressively.
- **Don't re-fetch to update the elapsed percentage.** `elapsedPercent(at:)` is computed from the time you pass in — just re-evaluate it every ~30 s.
- When a window passes `resetsAt`, the stored numbers are pre-reset: show 0 % and trigger a refresh (`isPastReset(at:)`).
- On failure, keep the last good data and just flag the error. Show `fetchedAt`'s age: a provider that is rate-limiting usage reads hands back its last reading, and `fetchedAt` is when that reading was made.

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
                case let .failure(error): errors[provider] = error.message   // keep the old data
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
            Text(used.map { "\(Int($0))%" } ?? "–")                        // nil = unknown, don't show 0 %
            Text(window.elapsedPercent(at: now).map { "\(Int($0))% elapsed" } ?? "")
        }
    }
}
```

## Rust

`rust/` is a crate (`aiusagekit`, plus an `aiusage` binary) that reads the same three providers the same way and shares everything on disk with the Swift package: the cache files byte for byte, the `flock` locks, the notification and the log. A Swift app and a Rust program asking at the same moment cost one CLI run between them — measured both ways round.

```rust
use aiusagekit::{fetch, fetch_all, Provider, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT};

let usage = fetch(Provider::Claude, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT)?;
for (provider, result) in fetch_all(&Provider::ALL, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT) { /* … */ }
```

It is synchronous (no async runtime) and macOS-only today; everything that would change for Linux — the cache location and how other programs hear about a write — is confined to `rust/src/platform.rs`.

```bash
cd rust
cargo test                                        # unit tests
cargo test -- --ignored --nocapture live_         # real runs against this Mac's CLIs
cargo run --bin aiusage -- --json                 # same arguments and output as the Swift aiusage
```

## Data model

`ProviderUsage`

| Field | Meaning |
|---|---|
| `provider` | `.claude` / `.antigravity` / `.grok` |
| `plan` | Subscription tier, e.g. `Max`, `SuperGrok`, `Google AI Pro` (Antigravity's only from its status line) |
| `accountEmail` | Always `nil` now; kept for source compatibility |
| `windows` | `[UsageWindow]`, stable order: 5-hour before weekly; for Antigravity the provider's own order |
| `fetchedAt` | When the provider produced these numbers (for Claude, when Claude Code made the reading) |
| `source` | Which path produced it (debugging): `claude.get-usage`, `claude.cache`, `antigravity.cli`, `antigravity.statusline-file`, `grok.cli` |

`UsageWindow`

| Field | Meaning |
|---|---|
| `id` | Stable id, see below. Safe to persist (e.g. "which windows to show") |
| `title` / `group` | English display title / group name (`Gemini`, `Claude/GPT`, a model name for Claude's model-scoped limits, otherwise `nil`) |
| `kind` | `.session` (5-hour) / `.weekly` / `.other` |
| `usedPercent` | 0–100. **`nil` means the provider didn't report usage** — don't render it as 0 % |
| `resetsAt` | Next reset (`nil` when the provider reports none — Antigravity says 1970 for a group never used) |
| `windowSeconds` | Window length (5 h = 18000, 1 week = 604800) |
| `elapsedPercent(at:)` | `(now − (resetsAt − windowSeconds)) / windowSeconds`, clamped to 0–100 |
| `isPastReset(at:)` | Whether `resetsAt` has passed |

All types are `Codable` and `Sendable`.

Window ids:

| Provider | ids |
|---|---|
| `claude` | `claude.session`, `claude.weekly`; model-scoped limits as `claude.weekly.<model>` (e.g. `claude.weekly.fable`) |
| `antigravity` | `antigravity.gemini-5h`, `antigravity.gemini-weekly`, `antigravity.3p-5h`, `antigravity.3p-weekly`, `antigravity.argon-weekly`; any other bucket as `antigravity.<bucket id>` |
| `grok` | `grok.weekly` |

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| A provider says signed out / expired / "no plan limits" | Run its CLI once in a terminal (`claude`, `agy`, `grok`) and sign in again. Claude needs a claude.ai subscription login; an API key or `setup-token` has no plan limits to report |
| Command not found when launched from Finder / launchd | GUI apps get a short `PATH`. The package adds `~/.local/bin`, `~/.grok/bin`, `~/.claude/local`, `/opt/homebrew/bin`, `/usr/local/bin`; edit `environment()` in `AIUsage.swift` (and `rust/src/child.rs`) if your CLIs live elsewhere |
| Claude's numbers look old | Claude Code's usage endpoint rate-limits reads, and Claude Code then serves its last reading. `fetchedAt` says when that reading was made |
| Grok occasionally fails | Its billing call is quick but can fail under load; the package retries once automatically |

## Debug CLI

```bash
swift run aiusage                  # all providers, table
swift run aiusage claude grok      # selected providers
swift run aiusage --fresh          # force a run (still shared with other programs asking now)
swift run aiusage --json           # JSON, including elapsedPercent
swift test                         # unit tests
```

## Adding a provider

1. Add a case to `AIProvider` in `Models.swift` (and `Provider` in `rust/src/model.rs`).
2. Write its reader next to `ClaudeProbe.swift` / `GrokProbe.swift` / `AntigravityProbe.swift`, and the Rust twin in `rust/src/`. Only paths that leave the login with the provider's own CLI: no cookies, no reading tokens.
3. Route it in `fetchUnbounded` in `AIUsage.swift` and `live_once` in `rust/src/lib.rs`.
4. Check real output with `swift run aiusage <name>` and `cargo run --bin aiusage -- <name>`, and add unit tests on both sides.

## Notes

- Not affiliated with Anthropic, Google, xAI or CodexBar. `get_usage` and the structured usage report are undocumented, experimental parts of Claude Code; if they change, the package reports an error rather than a wrong number.

## License

[MIT](LICENSE).
