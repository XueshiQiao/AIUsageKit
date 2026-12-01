import Darwin
import Foundation

/// Claude 的用量：问用户自己装的 `claude`，发一条 `get_usage` 控制请求。
///
/// 为什么是这条路、每个参数和环境变量为什么在、哪些开关测出来不能加，都记在
/// `docs/investigation-provider-probes.md` 第 2 节。改这里之前先读那一节。要点：
/// - 不读、不刷新 Claude Code 的登录凭证，取数完全交给 `claude` 自己；
/// - `skip_behaviors` 跳过「最近 7 天会话记录」的统计，聊天记录多的机器上这是主要开销；
/// - 不调用模型：回答里一旦出现模型轮次就当失败处理，绝不把它当成正常结果；
/// - 数据年龄看 `~/.claude.json` 里 `cachedUsageUtilization.fetchedAtMs`：`claude` 没取到新数据时
///   会默默返回旧缓存，回答本身不说。
///
/// Rust 版（`rust/src/claude.rs`）必须和这里保持同样的参数、环境变量、窗口编号和判断规则。
enum ClaudeProbe {
    static let source = "claude.get-usage"
    static let cacheSource = "claude.cache"

    /// `claude` 自己的额度缓存在这么多秒内算新鲜（Claude Code 2.1.275 起各进程共用一分钟内的读数）。
    static let claudeCacheFreshSeconds: TimeInterval = 60

    static let requestID = "aiusage"
    static let requestLine =
        #"{"type":"control_request","request_id":"aiusage","request":{"subtype":"get_usage","skip_behaviors":true}}"#

    /// 被改走 API 计费时，`claude` 报的是 token 花费而不是套餐额度，所以这几个变量在设置里清空、在环境里删掉。
    static let routingVariables = [
        "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
    ]

    static var arguments: [String] {
        let blanked = Self.routingVariables.map { "\"\($0)\":\"\"" }.joined(separator: ",")
        return [
            "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            "--no-session-persistence",
            "--strict-mcp-config", "--mcp-config", #"{"mcpServers":{}}"#,
            "--tools", "", "--disable-slash-commands", "--setting-sources", "user", "--max-turns", "1",
            "--settings", "{\"disableAllHooks\":true,\"env\":{\(blanked)}}",
        ]
    }

    /// 能跳过的都跳过。`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` 不在这里，而且会被删掉：
    /// 设了它 `claude` 不再去取新数据，只返回本地缓存（实测）。
    static let environmentOverrides: [String: String] = [
        "DISABLE_AUTOUPDATER": "1",
        "DISABLE_UPDATES": "1",
        "DISABLE_TELEMETRY": "1",
        "DISABLE_ERROR_REPORTING": "1",
        "DISABLE_INSTALLATION_CHECKS": "1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1",
        "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS": "1",
        "CLAUDE_CODE_DISABLE_TERMINAL_TITLE": "1",
        "CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING": "1",
        "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS": "1",
        "CLAUDE_CODE_DISABLE_CRON": "1",
        "CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS": "1",
        "CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES": "1",
        "CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS": "1",
    ]

    /// 从 Claude Code 会话里启动的程序会继承这两个，`claude` 会以为自己是被嵌套调用的。
    static let removedVariables = ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"]

    static func childEnvironment(from base: [String: String]) -> [String: String] {
        var env = base
        for key in Self.removedVariables + Self.routingVariables {
            env.removeValue(forKey: key)
        }
        env.merge(Self.environmentOverrides) { _, new in new }
        return env
    }

    // MARK: - 取数

    /// 一次取数：先看 `claude` 自己的缓存，不够新再启动 `claude`。
    /// - Parameter previousPlan: 走缓存时 `claude` 的缓存里没有套餐名，沿用上一次写盘的。
    static func fetch(environment base: [String: String], previousPlan: String?) async throws -> ProviderUsage {
        let configURL = Self.claudeConfigURL(environment: base)
        let now = Date()
        if let cached = Self.readClaudeCache(configURL: configURL),
           now.timeIntervalSince(cached.fetchedAt) < Self.claudeCacheFreshSeconds,
           let usage = try? Self.usage(
               rateLimits: cached.utilization, plan: previousPlan, fetchedAt: cached.fetchedAt,
               source: Self.cacheSource, requireModelRows: true)
        {
            return usage
        }

        guard let binary = Self.resolveBinary(environment: base) else {
            throw AIUsageError(provider: .claude, message: "claude not found in PATH")
        }
        let stdout = try await Self.run(binary: binary, environment: Self.childEnvironment(from: base))
        let reply = try Self.parseReply(stdout)

        // 回答来自 claude 的缓存还是刚取的，回答本身不说；用缓存里的取回时间判断。
        // 缓存里的 5 小时重置时间和回答一致，才认定是同一次读数。
        var fetchedAt = Date()
        if let cached = Self.readClaudeCache(configURL: configURL),
           Self.sameReading(cached.utilization, reply.rateLimits)
        {
            fetchedAt = cached.fetchedAt
        }
        return try Self.usage(
            rateLimits: reply.rateLimits, plan: Self.planName(reply.subscriptionType),
            fetchedAt: fetchedAt, source: Self.source, requireModelRows: false)
    }

    /// 只信 PATH 里找到的第一个 `claude`：就是用户自己运行的那一份。
    /// 版本不一致的多个 claude 共用一个钥匙串项会被撤销登录（claude-code#101649），所以绝不自带、不固定版本。
    static func resolveBinary(environment: [String: String]) -> String? {
        Subprocess.resolve("claude", environment: environment)
    }

    /// 启动 `claude`，写一行请求后关掉标准输入，读到它退出为止。
    /// 固定在一个空文件夹（`claude-probe`）里运行：不读到某个工程的 `.claude/`、`.mcp.json`，
    /// 也不在 `~/.claude/projects` 下按不同文件夹留下目录。超时由调用方的取消触发，子进程整组停掉。
    static func run(binary: String, environment: [String: String]) async throws -> Data {
        let process: Subprocess
        do {
            process = try Subprocess.launch(
                executable: binary, arguments: Self.arguments, environment: environment,
                directory: Subprocess.probeDirectory("claude-probe"), withStdin: true, captureStderr: false)
        } catch {
            throw AIUsageError(provider: .claude, message: "could not start claude")
        }
        process.write(Data((Self.requestLine + "\n").utf8))
        process.closeStdin()
        let data = await Subprocess.runBlocking(process) {
            let (out, end) = process.read(until: .distantFuture)
            if end == .eof { process.waitForExit(until: Date().addingTimeInterval(5)) }
            return out
        }
        try Task.checkCancellation()
        return data
    }

    // MARK: - 解析回答

    struct Reply {
        let rateLimits: [String: Any]
        let subscriptionType: String?
    }

    /// 从 `claude` 的标准输出里找我们那条请求的回答。
    static func parseReply(_ stdout: Data) throws -> Reply {
        var reply: Reply?
        var failure: String?
        for line in stdout.split(separator: UInt8(ascii: "\n")) {
            guard let event = try? JSONSerialization.jsonObject(with: Data(line)) as? [String: Any] else { continue }
            let type = event["type"] as? String
            // 不该有任何模型轮次。出现了就当失败，绝不当成正常结果用（docs 2.6 第 3 条）。
            if type == "assistant",
               let message = event["message"] as? [String: Any],
               (message["model"] as? String) != "<synthetic>"
            {
                throw AIUsageError(provider: .claude, message: "claude started a model turn")
            }
            if type == "result", let turns = event["num_turns"] as? Int, turns > 0 {
                throw AIUsageError(provider: .claude, message: "claude started a model turn")
            }
            guard type == "control_response",
                  let response = event["response"] as? [String: Any],
                  (response["request_id"] as? String) == Self.requestID
            else { continue }
            guard (response["subtype"] as? String) == "success",
                  let body = response["response"] as? [String: Any]
            else {
                failure = "claude refused the usage request"
                continue
            }
            guard (body["rate_limits_available"] as? Bool) == true,
                  let rateLimits = body["rate_limits"] as? [String: Any]
            else {
                // 没有登录 claude.ai、或者是 setup-token / API key 登录：没有套餐额度可读。
                failure = "claude reports no plan limits (not signed in to a Claude subscription?)"
                continue
            }
            reply = Reply(rateLimits: rateLimits, subscriptionType: body["subscription_type"] as? String)
        }
        if let reply { return reply }
        throw AIUsageError(provider: .claude, message: failure ?? "claude gave no usage answer")
    }

    /// `rate_limits`（或 claude 缓存里结构相同的 `utilization`）→ 窗口。
    ///
    /// 只读三样：`five_hour`、`seven_day`，以及按模型的周额度。按模型的周额度在回答里是 `model_scoped`，
    /// 在 claude 的缓存里只有 `limits` 里的 `weekly_scoped`；`limits` 不总是有（docs 2.5），所以两处都看。
    /// 其余三十多个代号一样的字段随时会变，一律不碰。
    /// - Parameter requireModelRows: 走 claude 缓存时为 true：两处都没有按模型的数据，就不能确定是
    ///   「这个账号没有单模型额度」还是「这份缓存不完整」，宁可去启动 `claude`。
    static func usage(
        rateLimits: [String: Any], plan: String?, fetchedAt: Date, source: String, requireModelRows: Bool
    ) throws -> ProviderUsage {
        guard let fiveHour = rateLimits["five_hour"] as? [String: Any],
              let sevenDay = rateLimits["seven_day"] as? [String: Any]
        else {
            throw AIUsageError(provider: .claude, message: "usage answer has no 5-hour or weekly window")
        }
        var windows = [
            UsageWindow(
                id: "claude.session", title: "5-hour", group: nil, kind: .session,
                usedPercent: Self.number(fiveHour["utilization"]),
                resetsAt: Self.date(fiveHour["resets_at"]), windowSeconds: 5 * 3600),
            UsageWindow(
                id: "claude.weekly", title: "Weekly", group: nil, kind: .weekly,
                usedPercent: Self.number(sevenDay["utilization"]),
                resetsAt: Self.date(sevenDay["resets_at"]), windowSeconds: 7 * 86400),
        ]

        var models: [(name: String, used: Double?, resets: Date?)] = []
        if let scoped = rateLimits["model_scoped"] as? [[String: Any]] {
            for entry in scoped {
                guard let name = entry["display_name"] as? String, !name.isEmpty else { continue }
                models.append((name, Self.number(entry["utilization"]), Self.date(entry["resets_at"])))
            }
        } else if let limits = rateLimits["limits"] as? [[String: Any]] {
            for entry in limits where (entry["kind"] as? String) == "weekly_scoped" {
                guard let scope = entry["scope"] as? [String: Any],
                      let model = scope["model"] as? [String: Any],
                      let name = model["display_name"] as? String, !name.isEmpty
                else { continue }
                models.append((name, Self.number(entry["percent"]), Self.date(entry["resets_at"])))
            }
        } else if requireModelRows {
            throw AIUsageError(provider: .claude, message: "cached usage lacks model rows")
        }

        var seen = Set(windows.map(\.id))
        for model in models {
            let id = "claude.weekly." + Self.slug(model.name)
            guard seen.insert(id).inserted else { continue }
            windows.append(UsageWindow(
                id: id, title: "\(model.name) only", group: model.name, kind: .weekly,
                usedPercent: model.used, resetsAt: model.resets, windowSeconds: 7 * 86400))
        }
        return ProviderUsage(
            provider: .claude, plan: plan, accountEmail: nil, windows: windows, fetchedAt: fetchedAt, source: source)
    }

    /// `Fable` → `fable`，`Opus 4` → `opus-4`。和 CodexBar 时代写进缓存的 `claude.weekly.fable` 一致。
    static func slug(_ name: String) -> String {
        var out = ""
        var pendingDash = false
        for scalar in name.lowercased().unicodeScalars {
            if CharacterSet.alphanumerics.contains(scalar), scalar.isASCII {
                if pendingDash, !out.isEmpty { out.append("-") }
                pendingDash = false
                out.unicodeScalars.append(scalar)
            } else {
                pendingDash = true
            }
        }
        return out.isEmpty ? "model" : out
    }

    /// `max` → `Max`，`pro` → `Pro`。
    static func planName(_ subscriptionType: String?) -> String? {
        guard let raw = subscriptionType?.trimmingCharacters(in: .whitespaces), !raw.isEmpty else { return nil }
        return raw.prefix(1).uppercased() + raw.dropFirst()
    }

    static func number(_ value: Any?) -> Double? {
        guard let n = value as? NSNumber, CFGetTypeID(n) != CFBooleanGetTypeID() else { return nil }
        let d = n.doubleValue
        return d.isFinite ? d : nil
    }

    static func date(_ value: Any?) -> Date? {
        guard let text = value as? String else { return nil }
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        return UsageWindow.plausibleResetDate(fractional.date(from: text) ?? plain.date(from: text))
    }

    // MARK: - claude 自己的额度缓存（~/.claude.json）

    struct ClaudeCache {
        let fetchedAt: Date
        let utilization: [String: Any]
    }

    /// `CLAUDE_CONFIG_DIR` 设了就在它下面，否则是 `~/.claude.json`。
    static func claudeConfigURL(environment: [String: String]) -> URL {
        if let dir = environment["CLAUDE_CONFIG_DIR"], !dir.isEmpty {
            return URL(fileURLWithPath: dir, isDirectory: true).appendingPathComponent(".claude.json")
        }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".claude.json")
    }

    /// 只认当前登录账号的那份：换过账号后，缓存里可能还是上一个账号的读数。
    /// 这是 Claude Code 的内部文件，格式没有承诺；读不懂就返回 nil，调用方照常启动 `claude`。
    static func readClaudeCache(configURL: URL) -> ClaudeCache? {
        guard let data = try? Data(contentsOf: configURL),
              let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let cache = root["cachedUsageUtilization"] as? [String: Any],
              let fetchedAtMs = Self.number(cache["fetchedAtMs"]),
              let utilization = cache["utilization"] as? [String: Any],
              let cacheAccount = cache["accountUuid"] as? String,
              let account = (root["oauthAccount"] as? [String: Any])?["accountUuid"] as? String,
              cacheAccount == account
        else { return nil }
        return ClaudeCache(fetchedAt: Date(timeIntervalSince1970: fetchedAtMs / 1000), utilization: utilization)
    }

    /// 两份数据的 5 小时和每周重置时间（精确到微秒，每次读数都不同）都一致，才算同一次读数。
    static func sameReading(_ a: [String: Any], _ b: [String: Any]) -> Bool {
        for key in ["five_hour", "seven_day"] {
            let x = (a[key] as? [String: Any])?["resets_at"] as? String
            let y = (b[key] as? [String: Any])?["resets_at"] as? String
            guard let x, x == y else { return false }
        }
        return true
    }
}
