import Foundation

/// 支持的厂商。每家走哪条取数路径写死在 `AIUsage.swift` 的 `fetchUnbounded` 里。
public enum AIProvider: String, CaseIterable, Codable, Sendable {
    /// Claude Code 订阅（Pro / Max）。
    case claude
    /// Antigravity 的配额：Gemini 组、Claude/GPT（第三方）组，以及 Pro 等档位可能出现的单独分组（如 Argon）。
    /// 个人 / AI Pro / Ultra 账号的 Gemini 额度现在只能从这里拿（Gemini CLI 那条路谷歌 2026-06 已关）。
    case antigravity
    /// SuperGrok 订阅。
    case grok

    public var displayName: String {
        switch self {
        case .claude: "Claude"
        case .antigravity: "Antigravity"
        case .grok: "Grok"
        }
    }
}

/// 一个额度窗口：比如「Claude 5 小时」「Gemini 每周」「Fable 每周（单独额度）」。
public struct UsageWindow: Codable, Equatable, Sendable, Identifiable {
    public enum Kind: String, Codable, Sendable {
        /// 5 小时滚动窗口。
        case session
        /// 每周窗口。
        case weekly
        /// 其他长度或未知长度。
        case other
    }

    /// 稳定的标识，可用来存设置、做匹配。例：`claude.session`、`claude.weekly`、`claude.weekly.fable`、
    /// `antigravity.gemini-5h`、`antigravity.3p-weekly`、`grok.weekly`。
    public let id: String
    /// 给人看的名字。例：`5-hour`、`Weekly`、`Fable only`、`Gemini 5-hour`、`Claude/GPT weekly`。
    public let title: String
    /// 分组。Antigravity 是 `Gemini` / `Claude/GPT` / `Gemini 4 Argon` 这类；Claude 的单模型额度是模型名；其余为 nil。
    public let group: String?
    public let kind: Kind
    /// 已用百分比 0–100。厂商没给出用量时为 nil（不要当成 0 或 100 显示）。
    public let usedPercent: Double?
    /// 下次重置时间。厂商给的是不可能的时间（如 Unix 纪元 1970-01-01）时为 nil，见 `plausibleResetDate`。
    public let resetsAt: Date?
    /// 窗口长度（秒）。5 小时 = 18000，每周 = 604800。
    public let windowSeconds: TimeInterval?

    public init(
        id: String, title: String, group: String?, kind: Kind,
        usedPercent: Double?, resetsAt: Date?, windowSeconds: TimeInterval?)
    {
        self.id = id
        self.title = title
        self.group = group
        self.kind = kind
        self.usedPercent = usedPercent
        self.resetsAt = resetsAt
        self.windowSeconds = windowSeconds
    }

    // 解码也要过一遍 `plausibleResetDate`：旧版本已经把 1970 写进了共享缓存文件，
    // 不在读回时纠正，就得等下一次真实取数覆盖那份文件，在这之前门控照样每次都判「已过重置」。
    // 应用自己解码 `ProviderUsage` / `UsageWindow` 时也走这里，看到的结论和库内一致。
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.init(
            id: try c.decode(String.self, forKey: .id),
            title: try c.decode(String.self, forKey: .title),
            group: try c.decodeIfPresent(String.self, forKey: .group),
            kind: try c.decode(Kind.self, forKey: .kind),
            usedPercent: try c.decodeIfPresent(Double.self, forKey: .usedPercent),
            resetsAt: Self.plausibleResetDate(try c.decodeIfPresent(Date.self, forKey: .resetsAt)),
            windowSeconds: try c.decodeIfPresent(TimeInterval.self, forKey: .windowSeconds))
    }

    /// 早于 2000-01-01 的重置时间一律当作「没有重置时间」。
    ///
    /// 没有 Claude/GPT 额度的 Antigravity 账号，`3p-5h` / `3p-weekly` 两个桶的重置时间是 Unix 纪元
    /// `1970-01-01T00:00:00Z`（`reset_in_seconds` 为 0）：状态行文件和 `agy -p /usage` 的报告里都是这样。
    /// 它的意思是「这个窗口没有重置时间」，不是「早就重置过了」；当成真实时间的话，`isPastReset` 永远为真，
    /// 应用会把这个窗口显示成「已过重置、数据过期」。
    /// 门控那边已经不看 3p 窗口了（`SharedCache.countsForResetDecisions`），这里是另一道保险：
    /// 窗口进入 AIUsageKit 的几个入口（各家的读取、状态行解析、解码缓存文件）都过一遍这里，
    /// 哪个窗口带着这种时间进来，库内的判断和读缓存的应用看到的都是 nil。
    /// 公开的 `init` 不改写传入值：调用方自己构造的窗口，传什么就是什么。
    static func plausibleResetDate(_ date: Date?) -> Date? {
        guard let date, date >= Self.earliestPlausibleReset else { return nil }
        return date
    }

    /// 2000-01-01T00:00:00Z。
    static let earliestPlausibleReset = Date(timeIntervalSince1970: 946_684_800)

    /// 当前窗口里时间已经过去的百分比 0–100。
    ///
    /// 窗口起点 = 重置时间 − 窗口长度。比如 5 小时窗口还有 4 小时重置，就是过去了 20%。
    /// 拿它和 `usedPercent` 比，就知道用得快不快：用了 30% 但时间只过了 20%，说明超前了。
    /// 这是按传入时间现算的，UI 定时刷新这个值即可，不用重新请求厂商。
    /// 缺重置时间或窗口长度时返回 nil。
    public func elapsedPercent(at now: Date = Date()) -> Double? {
        guard let resetsAt, let windowSeconds, windowSeconds > 0 else { return nil }
        let start = resetsAt.addingTimeInterval(-windowSeconds)
        let elapsed = now.timeIntervalSince(start) / windowSeconds * 100
        return min(100, max(0, elapsed))
    }

    /// 已经过了重置时间（数据是重置前取的，已经过期）。
    public func isPastReset(at now: Date = Date()) -> Bool {
        guard let resetsAt else { return false }
        return now >= resetsAt
    }
}

/// 一家厂商的一次取数结果。
public struct ProviderUsage: Codable, Equatable, Sendable {
    public let provider: AIProvider
    /// 订阅档位，例如 `Max`、`SuperGrok`。拿不到时为 nil。
    public let plan: String?
    /// 账号邮箱。拿不到时为 nil。
    public let accountEmail: String?
    public let windows: [UsageWindow]
    public let fetchedAt: Date
    /// 是哪条路径取到的，排查问题用。例：`claude.get-usage`、`claude.cache`、`grok.cli`、`antigravity.cli`、
    /// `antigravity.statusline-file`（旧版本写过 `claude.cli`、`antigravity.cli-https`）。
    public let source: String
    /// 这份读数属于 agy 的哪个账号（`AgyAccount.tag`，邮箱摘要），只有 Antigravity 有。库内部用来判断状态行和缓存
    /// 是不是当前账号的，不参与编码：应用解码出来的 `ProviderUsage` 里它总是 nil。
    var accountTag: String? = nil

    enum CodingKeys: String, CodingKey {
        case provider, plan, accountEmail, windows, fetchedAt, source
    }

    public init(
        provider: AIProvider, plan: String?, accountEmail: String?,
        windows: [UsageWindow], fetchedAt: Date, source: String)
    {
        self.provider = provider
        self.plan = plan
        self.accountEmail = accountEmail
        self.windows = windows
        self.fetchedAt = fetchedAt
        self.source = source
    }

    public func window(id: String) -> UsageWindow? {
        self.windows.first { $0.id == id }
    }
}

public struct AIUsageError: Error, LocalizedError, Sendable {
    public enum Kind: String, Sendable {
        /// 厂商 / 命令行返回的错误（未登录、接口报错等）。
        case failed
        /// 超时。已经清理了这次启动的子进程。
        case timeout
        /// 这一家上一次取数还没真正结束，这次没有启动新进程。
        case busy
    }

    public let provider: AIProvider
    public let message: String
    public let kind: Kind

    public init(provider: AIProvider, message: String, kind: Kind = .failed) {
        self.provider = provider
        self.message = message
        self.kind = kind
    }

    public var isTimeout: Bool { self.kind == .timeout }
    public var isBusy: Bool { self.kind == .busy }

    public var errorDescription: String? {
        "\(self.provider.displayName): \(self.message)"
    }
}
