import Foundation

/// Antigravity 的真正取数：`agy usage --json`（约 6 秒，不调用模型）。
///
/// 它只在两道零启动门控（状态行文件、闲置复用，见 `SharedCache`）都没拦住时才运行。
/// CodexBarCore 原来的做法是先问 agy 内置的本地服务，但 agy 1.2.2 起那个服务要一个外部拿不到的 CSRF 口令，
/// 每次都被拒绝，最后还是退回 `agy -p /usage`；所以这里直接运行命令。agy 后来有了官方的 `agy usage`，
/// 输出的 JSON 和 `-p /usage` 一字不差（2026-12-03，agy 1.5.22 实测），现在用它。
/// 见 `docs/investigation-provider-probes.md` 第 4 节；Rust 版是 `rust/src/antigravity.rs`，两边保持一致。
enum AntigravityProbe {
    static let source = "antigravity.cli"
    /// 没登录的 agy 会说的话（小写）。`agy usage` 在标准错误说第二句，然后以退出码 1 结束（agy 1.5.22 实测）；
    /// 第一句是 `agy -p` 在等一个这里给不了的登录之前打印的，留着以防登录过期时还这么说。
    static let signInPrompts = ["authentication required", "please sign in"]

    struct Bucket {
        let key: String
        let id: String
        let title: String
        let group: String
        let kind: UsageWindow.Kind
        let seconds: TimeInterval
    }

    /// agy 报的桶，和缓存里一直以来用的窗口编号、标题。与 `SharedCache` 状态行解析的表一致。
    static let buckets: [Bucket] = [
        Bucket(key: "gemini-5h", id: "antigravity.gemini-5h", title: "Gemini 5-hour", group: "Gemini", kind: .session, seconds: 18_000),
        Bucket(key: "gemini-weekly", id: "antigravity.gemini-weekly", title: "Gemini weekly", group: "Gemini", kind: .weekly, seconds: 604_800),
        Bucket(key: "3p-5h", id: "antigravity.3p-5h", title: "Claude/GPT 5-hour", group: "Claude/GPT", kind: .session, seconds: 18_000),
        Bucket(key: "3p-weekly", id: "antigravity.3p-weekly", title: "Claude/GPT weekly", group: "Claude/GPT", kind: .weekly, seconds: 604_800),
        Bucket(key: "gemini-argon-wtu-weekly", id: "antigravity.argon-weekly", title: "Gemini 4 Argon weekly", group: "Gemini 4 Argon", kind: .weekly, seconds: 604_800),
    ]

    static func fetch(environment base: [String: String], timeout: TimeInterval) async throws -> ProviderUsage {
        guard let binary = Subprocess.resolve("agy", environment: base) else {
            throw AIUsageError(provider: .antigravity, message: "agy not found in PATH")
        }
        var env = base
        // 不自更新、不弹浏览器登录、不进交互式登录（hemsoft-dev/codexbar，agy 1.4.10 起有效）。
        env["AGY_CLI_DISABLE_AUTO_UPDATE"] = "true"
        env["AGY_CLI_NONINTERACTIVE_HEADLESS"] = "true"
        env["AGY_CLI_INTERACTIVE_HEADLESS"] = "false"
        let directory = Subprocess.probeDirectory("agy-probe")
        let logFile = "\(directory)/agy-\(getpid()).log"
        defer { try? FileManager.default.removeItem(atPath: logFile) }
        // agy 自己的截止时间比我们的早一点：慢的时候以 agy 的错误结束，而不是被我们强杀。
        let printTimeout = "\(max(5, Int(timeout) - 2))s"
        // `--log-file` 和 `--print-timeout` 是 agy 本身的参数，必须写在 `usage` 前面；
        // 写在后面 agy 会报 "flags provided but not defined" 并以退出码 2 结束（agy 1.5.22）。
        let arguments = ["--log-file", logFile, "--print-timeout", printTimeout, "usage", "--json"]
        let process: Subprocess
        do {
            process = try Subprocess.launch(
                executable: binary, arguments: arguments, environment: env, directory: directory,
                withStdin: false, captureStderr: true)
        } catch {
            throw AIUsageError(provider: .antigravity, message: "could not start agy")
        }
        let deadline = Date().addingTimeInterval(timeout)
        let (out, end) = await Subprocess.runBlocking(process) {
            let result = process.read(until: deadline, abortPhrases: Self.signInPrompts)
            if result.end == .eof {
                process.waitForExit(until: Date().addingTimeInterval(5))
            } else {
                process.stop()
            }
            return result
        }
        try Task.checkCancellation()
        // 这次读数属于哪个账号：agy 在 `--log-file` 里写了 `applyAuthResult`。只留摘要。
        let accountTag = AgyAccount.tag(inLogFile: logFile)
        let logText = (try? String(contentsOfFile: logFile, encoding: .utf8))?.lowercased() ?? ""
        let signedOut = end == .aborted || Self.signInPrompts.contains { logText.contains($0) }
        switch end {
        case .aborted:
            throw AIUsageError(provider: .antigravity, message: "agy is signed out")
        case .timedOut where signedOut:
            throw AIUsageError(provider: .antigravity, message: "agy is signed out")
        case .timedOut:
            throw AIUsageError(provider: .antigravity, message: "timed out after \(Int(timeout))s", kind: .timeout)
        case .eof, .satisfied:
            do {
                var usage = try Self.parseReport(out, now: Date())
                usage.accountTag = accountTag
                return usage
            } catch where signedOut {
                throw AIUsageError(provider: .antigravity, message: "agy is signed out")
            }
        }
    }

    /// `{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[{"name":…,"buckets":[…]}]}}}`
    static func parseReport(_ stdout: Data, now: Date) throws -> ProviderUsage {
        func fail(_ message: String) -> AIUsageError { AIUsageError(provider: .antigravity, message: message) }
        guard let root = try? JSONSerialization.jsonObject(with: stdout) as? [String: Any] else {
            throw fail("agy gave no usage report")
        }
        if let turns = root["num_turns"] as? Int, turns > 0 { throw fail("agy started a model turn") }
        let command = root["command"] as? [String: Any]
        guard (root["status"] as? String) == "SUCCESS", (command?["name"] as? String) == "usage" else {
            throw fail("agy gave no usage report (signed out?)")
        }
        guard let groups = (command?["data"] as? [String: Any])?["groups"] as? [[String: Any]] else {
            throw fail("agy usage report has no groups")
        }
        var windows: [UsageWindow] = []
        for group in groups {
            let short = Self.shortGroup(group["name"] as? String ?? "")
            for bucket in group["buckets"] as? [[String: Any]] ?? [] {
                guard let key = bucket["id"] as? String else { continue }
                let window = bucket["window"] as? String ?? ""
                let id: String, title: String, groupName: String, kind: UsageWindow.Kind, seconds: TimeInterval?
                if let known = Self.buckets.first(where: { $0.key == key }) {
                    (id, title, groupName, kind, seconds) = (known.id, known.title, known.group, known.kind, known.seconds)
                } else {
                    let label: String
                    switch window {
                    case "5h": (kind, label, seconds) = (.session, "5-hour", 18_000)
                    case "weekly": (kind, label, seconds) = (.weekly, "weekly", 604_800)
                    default: (kind, label, seconds) = (.other, window, nil)
                    }
                    (id, title, groupName) = ("antigravity.\(key)", "\(short) \(label)", short)
                }
                guard !windows.contains(where: { $0.id == id }) else { continue }
                windows.append(UsageWindow(
                    id: id, title: title, group: groupName, kind: kind,
                    usedPercent: Self.remainingFraction(bucket).map(Self.usedFromRemaining),
                    resetsAt: UsageWindow.plausibleResetDate(Self.resetTime(bucket)),
                    windowSeconds: seconds))
            }
        }
        guard !windows.isEmpty else { throw fail("no quota windows returned") }
        return ProviderUsage(
            provider: .antigravity, plan: nil, accountEmail: nil, windows: windows, fetchedAt: now, source: Self.source)
    }

    static func remainingFraction(_ obj: [String: Any]) -> Double? {
        let value = ClaudeProbe.number(obj["remaining_fraction"]) ?? ClaudeProbe.number(obj["remainingFraction"])
        guard let value, value >= 0, value <= 1.5 else { return nil }
        return value
    }

    static func resetTime(_ obj: [String: Any]) -> Date? {
        guard let text = (obj["reset_time"] as? String) ?? (obj["resetTime"] as? String) else { return nil }
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        return fractional.date(from: text) ?? plain.date(from: text)
    }

    static func usedFromRemaining(_ remaining: Double) -> Double {
        max(0, ((1.0 - min(1.0, remaining)) * 100.0).rounded())
    }

    /// `Gemini Models` → `Gemini`，`Claude and GPT models` → `Claude/GPT`。
    static func shortGroup(_ name: String) -> String {
        var base = name
        for suffix in [" Models", " models"] where base.hasSuffix(suffix) {
            base = String(base.dropLast(suffix.count))
        }
        return base.caseInsensitiveCompare("Claude and GPT") == .orderedSame ? "Claude/GPT" : base
    }
}
