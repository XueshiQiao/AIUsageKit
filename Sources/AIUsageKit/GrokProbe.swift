import Foundation

/// Grok 的用量：启动 `grok agent stdio`（grok 给编辑器用的 ACP 模式），发 `initialize`，再发 `_x.ai/billing`。
///
/// 去 xAI 查账单的网络请求是 grok 自己用它自己的登录发的，这里不读任何凭证。
/// 方法名必须带下划线：`x.ai/billing` 返回 `Method not found`（grok 1.0.92 实测）。
/// 见 `docs/investigation-provider-probes.md` 第 3 节；Rust 版是 `rust/src/grok.rs`，两边保持一致。
enum GrokProbe {
    static let source = "grok.cli"

    static func fetch(environment: [String: String], timeout: TimeInterval) async throws -> ProviderUsage {
        guard let binary = Subprocess.resolve("grok", environment: environment) else {
            throw AIUsageError(provider: .grok, message: "grok not found in PATH")
        }
        let process: Subprocess
        do {
            process = try Subprocess.launch(
                executable: binary, arguments: ["agent", "stdio"], environment: environment,
                directory: Subprocess.probeDirectory("grok-probe"), withStdin: true, captureStderr: false)
        } catch {
            throw AIUsageError(provider: .grok, message: "could not start grok")
        }
        let initialize = #"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"aiusagekit","version":"1"}}}"#
        let billing = #"{"jsonrpc":"2.0","id":1,"method":"_x.ai/billing","params":{}}"#
        process.write(Data((initialize + "\n" + billing + "\n").utf8))

        let deadline = Date().addingTimeInterval(timeout)
        // grok 不会自己退出：读到 id 为 1 的回答就关掉标准输入、整组停掉。
        let (out, end) = await Subprocess.runBlocking(process) {
            let result = process.read(until: deadline) { data in Self.answer(in: data) != nil }
            process.closeStdin()
            process.stop()
            return result
        }
        try Task.checkCancellation()
        guard let answer = Self.answer(in: out) else {
            if end == .timedOut {
                throw AIUsageError(provider: .grok, message: "timed out after \(Int(timeout))s", kind: .timeout)
            }
            throw AIUsageError(provider: .grok, message: "grok gave no billing answer")
        }
        if let error = answer["error"] as? [String: Any] {
            // 只取 grok 那句简短的协议错误，不带任何可能有账号细节的内容。
            let message = String((error["message"] as? String ?? "error").prefix(80))
            throw AIUsageError(provider: .grok, message: "grok billing refused: \(message)")
        }
        guard let result = answer["result"] as? [String: Any] else {
            throw AIUsageError(provider: .grok, message: "grok gave no billing answer")
        }
        return try Self.parseBilling(result, now: Date())
    }

    /// 输出里 `id` 为 1 的那条消息。
    static func answer(in data: Data) -> [String: Any]? {
        for line in data.split(separator: UInt8(ascii: "\n")) {
            guard let message = try? JSONSerialization.jsonObject(with: Data(line)) as? [String: Any] else { continue }
            if let id = message["id"] as? Int, id == 1 { return message }
        }
        return nil
    }

    /// `{"config":{"creditUsagePercent":19.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":…,"end":…}},
    ///   "subscription_tier":"SuperGrok"}` → 一个窗口。
    static func parseBilling(_ result: [String: Any], now: Date) throws -> ProviderUsage {
        guard let config = result["config"] as? [String: Any] else {
            throw AIUsageError(provider: .grok, message: "billing answer has no config")
        }
        let used = ClaudeProbe.number(config["creditUsagePercent"])
        let period = config["currentPeriod"] as? [String: Any]
        func date(_ value: Any?) -> Date? {
            guard let text = value as? String else { return nil }
            let fractional = ISO8601DateFormatter()
            fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            let plain = ISO8601DateFormatter()
            plain.formatOptions = [.withInternetDateTime]
            return fractional.date(from: text) ?? plain.date(from: text)
        }
        let start = date(period?["start"]) ?? date(config["billingPeriodStart"])
        let end = date(period?["end"]) ?? date(config["billingPeriodEnd"])
        let type = period?["type"] as? String ?? ""
        var length: TimeInterval?
        if let start, let end, end > start { length = end.timeIntervalSince(start).rounded() }
        guard used != nil || end != nil else {
            throw AIUsageError(provider: .grok, message: "billing answer has no usage")
        }
        let window: UsageWindow
        if type.contains("WEEKLY") || length == 604_800 {
            window = UsageWindow(
                id: "grok.weekly", title: "Weekly", group: nil, kind: .weekly, usedPercent: used,
                resetsAt: UsageWindow.plausibleResetDate(end), windowSeconds: 604_800)
        } else {
            window = UsageWindow(
                id: "grok.primary", title: "Primary", group: nil, kind: length == 18_000 ? .session : .other,
                usedPercent: used, resetsAt: UsageWindow.plausibleResetDate(end), windowSeconds: length)
        }
        let plan = (result["subscription_tier"] as? String) ?? (result["subscriptionTier"] as? String)
        return ProviderUsage(
            provider: .grok, plan: plan, accountEmail: nil, windows: [window], fetchedAt: now, source: Self.source)
    }
}
