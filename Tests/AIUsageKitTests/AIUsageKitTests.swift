import Darwin
import Foundation
import Testing
@testable import AIUsageKit

struct ElapsedPercentTests {
    let reset = Date(timeIntervalSince1970: 1_000_000)

    func window(seconds: TimeInterval?, resetsAt: Date?) -> UsageWindow {
        UsageWindow(id: "t", title: "t", group: nil, kind: .session, usedPercent: 30, resetsAt: resetsAt, windowSeconds: seconds)
    }

    @Test func fiveHourWindowFourHoursLeftIsTwentyPercent() {
        let w = self.window(seconds: 5 * 3600, resetsAt: self.reset)
        let now = self.reset.addingTimeInterval(-4 * 3600)
        #expect(abs(w.elapsedPercent(at: now)! - 20) < 0.0001)
    }

    @Test func weeklyWindowHalfway() {
        let w = self.window(seconds: 7 * 86400, resetsAt: self.reset)
        let now = self.reset.addingTimeInterval(-3.5 * 86400)
        #expect(abs(w.elapsedPercent(at: now)! - 50) < 0.0001)
    }

    @Test func clampsOutsideWindow() {
        let w = self.window(seconds: 3600, resetsAt: self.reset)
        #expect(w.elapsedPercent(at: self.reset.addingTimeInterval(60)) == 100)
        #expect(w.elapsedPercent(at: self.reset.addingTimeInterval(-7200)) == 0)
        #expect(w.isPastReset(at: self.reset.addingTimeInterval(1)))
    }

    @Test func missingDataGivesNil() {
        #expect(self.window(seconds: nil, resetsAt: self.reset).elapsedPercent() == nil)
        #expect(self.window(seconds: 3600, resetsAt: nil).elapsedPercent() == nil)
    }
}

struct SharedCacheTests {
    func makeTempDir() -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("AIUsageKitTests-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func sampleUsage(
        provider: AIProvider = .claude,
        email: String? = "secret@example.com",
        used: Double = 42,
        resetsAt: Date = Date().addingTimeInterval(3600),
        fetchedAt: Date = Date()
    ) -> ProviderUsage {
        ProviderUsage(
            provider: provider,
            plan: "Max",
            accountEmail: email,
            windows: [
                UsageWindow(
                    id: "\(provider.rawValue).session",
                    title: "5-hour",
                    group: nil,
                    kind: .session,
                    usedPercent: used,
                    resetsAt: resetsAt,
                    windowSeconds: 18000
                ),
            ],
            fetchedAt: fetchedAt,
            source: "\(provider.rawValue).cli"
        )
    }

    @Test func stripsAccountEmailOnDiskAndIsolatesProviders() throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        let now = Date()
        let claude = self.sampleUsage(provider: .claude, email: "private-user@anthropic.com", used: 25, fetchedAt: now)
        SharedCache.writeSuccess(claude, now: now, baseDirectory: base)

        // 1. 磁盘原始 JSON 绝不包含邮箱字符串
        let fileURL = SharedCache.cacheFileURL(for: .claude, baseDirectory: base)
        let rawText = try String(contentsOf: fileURL, encoding: .utf8)
        #expect(!rawText.contains("private-user@anthropic.com"))
        #expect(!rawText.contains("accountEmail"))

        // 2. 读出后 accountEmail 为 nil，其它字段完整
        let record = SharedCache.readRecord(for: .claude, baseDirectory: base)
        let restored = record?.toProviderUsage()
        #expect(restored != nil)
        #expect(restored?.accountEmail == nil)
        #expect(restored?.plan == "Max")
        #expect(restored?.windows.first?.usedPercent == 25)

        // 3. 其它 provider 的缓存文件完全不存在（松耦合隔离）
        #expect(SharedCache.readRecord(for: .grok, baseDirectory: base) == nil)
    }

    @Test func evaluateFreshnessAndJustResetWithoutInfiniteLoop() {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        let t0 = Date(timeIntervalSince1970: 1_700_000_000)
        let resetAt = t0.addingTimeInterval(60) // t0 + 60s 重置
        let usage = self.sampleUsage(provider: .claude, resetsAt: resetAt, fetchedAt: t0)
        SharedCache.writeSuccess(usage, now: t0, baseDirectory: base)

        let recordBeforeReset = SharedCache.readRecord(for: .claude, baseDirectory: base)
        // 在 t0 + 30s（未过重置时间，age=30s < maxAge=180s）-> fresh
        #expect(SharedCache.evaluate(recordBeforeReset, maxAge: 180, now: t0.addingTimeInterval(30))
            == .fresh(age: 30, suppressedResetWindowID: nil))

        // 在 t0 + 65s（刚过重置时间，且 storedAt = t0 < resetAt）-> stale(window_reset)
        #expect(SharedCache.evaluate(recordBeforeReset, maxAge: 180, now: t0.addingTimeInterval(65))
            == .stale(reason: "window_reset(claude.session)"))

        // 假设在 t0 + 70s 重新取了一次，但服务端时钟慢了，返回的 resetsAt 依然是旧的 resetAt (t0 + 60s)
        // 因为 storedAt (t0 + 70s) >= resetAt (t0 + 60s)，不会死循环判 stale，而是 fresh 并标注 suppressed
        let tAfter = t0.addingTimeInterval(70)
        SharedCache.writeSuccess(usage, now: tAfter, baseDirectory: base)
        let recordAfterReset = SharedCache.readRecord(for: .claude, baseDirectory: base)
        #expect(SharedCache.evaluate(recordAfterReset, maxAge: 180, now: t0.addingTimeInterval(80))
            == .fresh(age: 10, suppressedResetWindowID: "claude.session"))
    }

    @Test func doubleCheckServesCacheEvenOnForceRefreshWhenPeerJustUpdated() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        // 模拟另一个进程先持有了 grok.lock
        let lockURL = SharedCache.lockFileURL(for: .grok, baseDirectory: base)
        let peerFD = open(lockURL.path, O_CREAT | O_RDWR | O_CLOEXEC, 0o600)
        #expect(peerFD >= 0)
        #expect(flock(peerFD, LOCK_EX | LOCK_NB) == 0)

        let counter = Counter()

        // 250ms 后模拟另一个进程完成了 CLI 刷新、写入缓存并释放锁
        let peerUsage = self.sampleUsage(provider: .grok, used: 77)
        Task.detached {
            try? await Task.sleep(for: .milliseconds(250))
            SharedCache.writeSuccess(peerUsage, now: Date(), baseDirectory: base)
            _ = flock(peerFD, LOCK_UN)
            _ = close(peerFD)
        }

        // 当前进程以 maxAge: 0（强制刷新）发起请求，应当等待 peer 释放锁并在 Double-Check 命中刚刚写入的缓存，不触发 liveFetcher
        let result = try await AIUsage.fetchCoordinated(
            .grok,
            maxAge: 0,
            timeout: 10,
            baseDirectory: base,
            liveFetcher: {
                await counter.increment()
                return self.sampleUsage(provider: .grok, used: 99)
            }
        )

        #expect(result.windows.first?.usedPercent == 77)
        #expect(await counter.value() == 0)

        // 检查日志是否完整记录了 LOCK_WAIT -> LOCK_ACQUIRED -> CACHE_HIT_AFTER_WAIT
        let logURL = base.appendingPathComponent("logs/usage.log")
        let logText = try String(contentsOf: logURL, encoding: .utf8)
        #expect(logText.contains("LOCK_WAIT"))
        #expect(logText.contains("LOCK_ACQUIRED mode=after_wait"))
        #expect(logText.contains("CACHE_HIT_AFTER_WAIT reason=peer_just_updated"))
    }
}

actor Counter {
    private var count = 0
    func increment() { self.count += 1 }
    func value() -> Int { self.count }
}

actor FlagBox {
    private var flag = false
    func setTrue() { self.flag = true }
    func get() -> Bool { self.flag }
}

@Suite(.serialized)
struct AntigravityHardeningTests {
    func makeTempDir() -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("AIUsageKitAgyTests-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func antigravityUsage(
        used: Double = 21,
        plan: String? = "Google AI Ultra",
        resetsAt: Date = Date().addingTimeInterval(3600),
        fetchedAt: Date = Date(),
        source: String = "antigravity.cli-https"
    ) -> ProviderUsage {
        ProviderUsage(
            provider: .antigravity,
            plan: plan,
            accountEmail: nil,
            windows: [
                UsageWindow(
                    id: "antigravity.gemini-5h",
                    title: "Gemini 5-hour",
                    group: "Gemini",
                    kind: .session,
                    usedPercent: used,
                    resetsAt: resetsAt,
                    windowSeconds: 5 * 3600
                ),
                UsageWindow(
                    id: "antigravity.gemini-weekly",
                    title: "Gemini weekly",
                    group: "Gemini",
                    kind: .weekly,
                    usedPercent: 11,
                    resetsAt: resetsAt.addingTimeInterval(86400),
                    windowSeconds: 7 * 86400
                ),
            ],
            fetchedAt: fetchedAt,
            source: source
        )
    }

    func writeStatusLineJSON(
        to url: URL,
        mtime: Date,
        planTier: String? = "Google AI Ultra",
        gemini5hRemaining: Double = 0.75,
        gemini5hReset: Date,
        otherReset: Date
    ) throws {
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        var root: [String: Any] = [
            "quota": [
                "gemini-5h": [
                    "remaining_fraction": gemini5hRemaining,
                    "reset_time": iso.string(from: gemini5hReset),
                ],
                "gemini-weekly": [
                    "remaining_fraction": 0.88,
                    "reset_time": iso.string(from: otherReset),
                ],
                "3p-5h": [
                    "remaining_fraction": 1.0,
                    "reset_time": iso.string(from: otherReset),
                ],
                "3p-weekly": [
                    "remaining_fraction": 0.90,
                    "reset_time": iso.string(from: otherReset),
                ],
                "gemini-argon-wtu-weekly": [
                    "remaining_fraction": 0.95,
                    "reset_time": iso.string(from: otherReset),
                ],
            ],
        ]
        if let planTier {
            root["plan_tier"] = planTier
        }
        let data = try JSONSerialization.data(withJSONObject: root, options: [.sortedKeys])
        try data.write(to: url)
        try FileManager.default.setAttributes([.modificationDate: mtime], ofItemAtPath: url.path)
    }

    @Test func environmentSanitizesSSHEnvAndDisablesAutoUpdate() {
        let dirty: [String: String] = [
            "PATH": "/usr/bin:/bin",
            "SSH_CONNECTION": "100.64.0.1 54321 100.64.0.2 22",
            "SSH_CLIENT": "100.64.0.1 54321 22",
            "SSH_TTY": "/dev/ttys009",
            "CODEXBAR_ALLOW_BROWSER_COOKIE_IMPORT": "1",
            "HOME": "/Users/tester",
        ]
        let clean = AIUsage.environment(from: dirty)
        #expect(clean["SSH_CONNECTION"] == nil)
        #expect(clean["SSH_CLIENT"] == nil)
        #expect(clean["SSH_TTY"] == nil)
        #expect(clean["CODEXBAR_ALLOW_BROWSER_COOKIE_IMPORT"] == nil)
        #expect(clean["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true")
        #expect(clean["PATH"]?.contains("/opt/homebrew/bin") == true)
    }

    @Test func statusLineParsesPlanTierRelaxesMaxAgeAndSyncsCacheWhenNewerThanStoredAt() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        let now = Date()
        let statusLineURL = base.appendingPathComponent("statusline.json")

        // 1. mtime 在 250s 前（超过旧版 120s，但在 max(180, 300)=300s 内），应命中并解析出 plan_tier
        try self.writeStatusLineJSON(
            to: statusLineURL,
            mtime: now.addingTimeInterval(-250),
            planTier: "Google AI Ultra",
            gemini5hRemaining: 0.72,
            gemini5hReset: now.addingTimeInterval(3600),
            otherReset: now.addingTimeInterval(86400)
        )
        let parsedWithin300 = SharedCache.readFreshAntigravityStatusLine(
            maxAge: 180,
            cachedStoredAt: nil,
            fileURL: statusLineURL,
            now: now
        )
        #expect(parsedWithin300?.plan == "Google AI Ultra")
        #expect(parsedWithin300?.windows.count == 5)
        #expect(parsedWithin300?.window(id: "antigravity.gemini-5h")?.usedPercent == 28)

        // 2. 若其中任一桶（如 gemini-5h）已过 resetsAt，即使其余 4 桶未过期也必须整份拒绝（不得漏桶放行）
        try self.writeStatusLineJSON(
            to: statusLineURL,
            mtime: now.addingTimeInterval(-10),
            planTier: "Google AI Ultra",
            gemini5hRemaining: 0.5,
            gemini5hReset: now.addingTimeInterval(-5),
            otherReset: now.addingTimeInterval(86400)
        )
        #expect(SharedCache.readFreshAntigravityStatusLine(
            maxAge: 240,
            cachedStoredAt: nil,
            fileURL: statusLineURL,
            now: now
        ) == nil)

        // 3. mtime 在 420s 前（超出 300s），但比本地缓存 storedAt (600s 前) 更新 -> fetchCoordinated 直接采纳并落盘，0 次 CLI
        let oldCached = self.antigravityUsage(used: 10, resetsAt: now.addingTimeInterval(3600), fetchedAt: now.addingTimeInterval(-600))
        SharedCache.writeSuccess(oldCached, now: now.addingTimeInterval(-600), baseDirectory: base)

        try self.writeStatusLineJSON(
            to: statusLineURL,
            mtime: now.addingTimeInterval(-420),
            planTier: "Google AI Ultra",
            gemini5hRemaining: 0.60,
            gemini5hReset: now.addingTimeInterval(3600),
            otherReset: now.addingTimeInterval(86400)
        )

        let cliCalls = Counter()
        let adopted = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 240,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: statusLineURL,
            antigravityActivityURLs: [],
            liveFetcher: {
                await cliCalls.increment()
                return self.antigravityUsage(used: 99)
            }
        )
        #expect(await cliCalls.value() == 0)
        #expect(adopted.plan == "Google AI Ultra")
        #expect(adopted.window(id: "antigravity.gemini-5h")?.usedPercent == 40)

        // 验证已同步写入 SharedCache 与详细决策日志
        let diskRecord = SharedCache.readRecord(for: .antigravity, baseDirectory: base)
        #expect(diskRecord?.plan == "Google AI Ultra")
        #expect(diskRecord?.source == "antigravity.statusline-file")
        #expect((diskRecord?.storedAt ?? .distantPast) >= now.addingTimeInterval(-2))

        let slLog = try String(contentsOf: base.appendingPathComponent("logs/usage.log"), encoding: .utf8)
        #expect(slLog.contains("STATUSLINE_HIT trigger=newer_than_cache"))
        #expect(slLog.contains("plan=\"Google AI Ultra\""))
    }

    @Test func idleGateReusesCacheWithoutTouchingStoredAtAndPenetratesOnActivityOrCeilingOrForce() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        let now = Date()
        let storedAt = now.addingTimeInterval(-600) // 10 分钟前采样（超过 maxAge=240s，但未满 3600s）
        let seeded = self.antigravityUsage(used: 33, resetsAt: now.addingTimeInterval(3600), fetchedAt: storedAt)
        SharedCache.writeSuccess(seeded, now: storedAt, baseDirectory: base)

        // 模拟 agy usage 自己退出时在 storedAt + 2s（<= 3s 余量内）刷过一次汇总库
        let walURL = base.appendingPathComponent("conversation_summaries.db-wal")
        try Data("wal".utf8).write(to: walURL)
        try FileManager.default.setAttributes(
            [.modificationDate: storedAt.addingTimeInterval(2.0)],
            ofItemAtPath: walURL.path
        )

        let cliCalls = Counter()
        // A. 闲置轮询（maxAge: 240）-> 0ms 复用缓存，且不覆盖刷新 storedAt
        let reused = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 240,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: base.appendingPathComponent("missing-statusline.json"),
            antigravityActivityURLs: [walURL],
            liveFetcher: {
                await cliCalls.increment()
                return self.antigravityUsage(used: 55)
            }
        )
        #expect(await cliCalls.value() == 0)
        #expect(reused.windows.first?.usedPercent == 33)
        let afterIdleRecord = SharedCache.readRecord(for: .antigravity, baseDirectory: base)
        #expect(abs((afterIdleRecord?.storedAt ?? .distantPast).timeIntervalSince(storedAt)) < 1.0)

        // B. 手动强制刷新（maxAge: 0）-> 穿透闲置门控
        let forced = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 0,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: base.appendingPathComponent("missing-statusline.json"),
            antigravityActivityURLs: [walURL],
            liveFetcher: {
                await cliCalls.increment()
                return self.antigravityUsage(used: 44)
            }
        )
        #expect(await cliCalls.value() == 1)
        #expect(forced.windows.first?.usedPercent == 44)

        // C. 重新种入 10 分钟前缓存，但汇总库在 storedAt + 10s 有新会话写入 -> 触发真实查询
        SharedCache.writeSuccess(seeded, now: storedAt, baseDirectory: base)
        try FileManager.default.setAttributes(
            [.modificationDate: storedAt.addingTimeInterval(10.0)],
            ofItemAtPath: walURL.path
        )
        let afterActivity = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 240,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: base.appendingPathComponent("missing-statusline.json"),
            antigravityActivityURLs: [walURL],
            liveFetcher: {
                await cliCalls.increment()
                return self.antigravityUsage(used: 66)
            }
        )
        #expect(await cliCalls.value() == 2)
        #expect(afterActivity.windows.first?.usedPercent == 66)

        // D. 超过 60 分钟（3605s）兜底上限 -> 即使无汇总文件活动也穿透刷新
        let expiredCeilingAt = now.addingTimeInterval(-3605)
        SharedCache.writeSuccess(seeded, now: expiredCeilingAt, baseDirectory: base)
        _ = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 240,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: base.appendingPathComponent("missing-statusline.json"),
            antigravityActivityURLs: [],
            liveFetcher: {
                await cliCalls.increment()
                return self.antigravityUsage(used: 77)
            }
        )
        #expect(await cliCalls.value() == 3)

        let idleLog = try String(contentsOf: base.appendingPathComponent("logs/usage.log"), encoding: .utf8)
        #expect(idleLog.contains("IDLE_REUSE action=skip_agy"))
        #expect(idleLog.contains("summaryFile=conversation_summaries.db-wal"))
        #expect(idleLog.contains("LIVE_SPAWN_REASON reason=force_refresh(maxAge=0)"))
        #expect(idleLog.contains("LIVE_SPAWN_REASON reason=activity_detected(file=conversation_summaries.db-wal"))
        #expect(idleLog.contains("LIVE_SPAWN_REASON reason=idle_ceiling_60m"))
    }

    @Test func offlineFallbackAndEmptyWindowsAreRejectedPreservingPreviousCacheWith120sBackoff() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        let now = Date()
        let oldAt = now.addingTimeInterval(-4000) // 超过 60m 上限以触发 liveFetcher
        let validCached = self.antigravityUsage(used: 48, resetsAt: now.addingTimeInterval(3600), fetchedAt: oldAt)
        SharedCache.writeSuccess(validCached, now: oldAt, baseDirectory: base)

        // 模拟 CodexBarCore 回退到 antigravity.offline（空窗口）
        await #expect(throws: AIUsageError.self) {
            _ = try await AIUsage.fetchCoordinated(
                .antigravity,
                maxAge: 240,
                timeout: 20,
                baseDirectory: base,
                statusLineURL: base.appendingPathComponent("missing-statusline.json"),
                antigravityActivityURLs: [],
                liveFetcher: {
                    ProviderUsage(
                        provider: .antigravity,
                        plan: nil,
                        accountEmail: nil,
                        windows: [],
                        fetchedAt: Date(),
                        source: "antigravity.offline"
                    )
                }
            )
        }

        // 旧有效窗口必须完整保留，且退避时长为 120s
        let preserved = SharedCache.readRecord(for: .antigravity, baseDirectory: base)
        #expect(preserved?.windows.first?.usedPercent == 48)
        #expect(preserved?.source == "antigravity.cli-https")
        #expect(preserved?.lastErrorKind == "failed")
        let retryRemaining = (preserved?.retryAfter ?? .distantPast).timeIntervalSinceNow
        #expect(retryRemaining > 100 && retryRemaining <= 125)

        let offlineLog = try String(contentsOf: base.appendingPathComponent("logs/usage.log"), encoding: .utf8)
        #expect(offlineLog.contains("OFFLINE_GUARD_REJECTED strategyID=antigravity.offline"))
        #expect(offlineLog.contains("preservedCachedWindows=2"))
    }

    @Test func retryLimitedToGrokAndBoundedFetchPropagatesCancellation() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }

        #expect(AIUsage.effectiveLiveTimeout(for: .antigravity, requested: 60) == 20)
        #expect(AIUsage.effectiveLiveTimeout(for: .antigravity, requested: 8) == 8)
        #expect(AIUsage.effectiveLiveTimeout(for: .claude, requested: 60) == 60)

        // 1. Antigravity 报错不重试（仅执行 1 次）
        let agyAttempts = Counter()
        await #expect(throws: AIUsageError.self) {
            _ = try await AIUsage.runWithProviderRetry(.antigravity, baseDirectory: base) {
                await agyAttempts.increment()
                throw AIUsageError(provider: .antigravity, message: "auth error", kind: .failed)
            }
        }
        #expect(await agyAttempts.value() == 1)

        // 2. Grok 首次报错会重试第 2 次并成功
        let grokAttempts = Counter()
        let grokOK = try await AIUsage.runWithProviderRetry(.grok, baseDirectory: base) {
            await grokAttempts.increment()
            if await grokAttempts.value() == 1 {
                throw AIUsageError(provider: .grok, message: "3s billing timeout", kind: .failed)
            }
            return ProviderUsage(
                provider: .grok,
                plan: "SuperGrok",
                accountEmail: nil,
                windows: [],
                fetchedAt: Date(),
                source: "grok.cli"
            )
        }
        #expect(await grokAttempts.value() == 2)
        #expect(grokOK.plan == "SuperGrok")

        // 3. runBounded 超时时立即调用 worker.cancel()，向工作闭包传播取消信号
        let cancelledFlag = FlagBox()
        await #expect(throws: AIUsageError.self) {
            _ = try await AIUsage.runBounded(.antigravity, timeout: 0.15, reapNames: []) {
                try await withTaskCancellationHandler {
                    try await Task.sleep(for: .seconds(10))
                    return self.antigravityUsage()
                } onCancel: {
                    Task { await cancelledFlag.setTrue() }
                }
            }
        }
        try await Task.sleep(for: .milliseconds(60))
        #expect(await cancelledFlag.get() == true)
    }
}

/// 没有 Claude/GPT 额度的 Antigravity 账号，3p 两个桶的重置时间是 1970-01-01（Unix 纪元）。
/// 3p 窗口不参与任何「快照能不能用、是否刚过重置」的判断（机主 2026-11-30 裁定），
/// 1970 本身也当作「没有重置时间」；两者都不能让门控每次都真的启动 agy。
struct EpochResetTimeTests {
    static let epoch = "1970-01-01T00:00:00Z"

    func makeTempDir() -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("AIUsageKitEpochTests-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func iso(_ date: Date) -> String {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f.string(from: date)
    }

    /// 按 Antigravity 实际写出的样子造一份状态行：Gemini 两个桶是真实时间，3p 两个桶是 1970。
    func writeStatusLine(to url: URL, mtime: Date, gemini5hReset: String, geminiWeeklyReset: String) throws {
        let json = """
        {"plan_tier":"Google AI Pro","quota":{
         "gemini-5h":{"remaining_fraction":0.78,"reset_time":"\(gemini5hReset)","reset_in_seconds":16547},
         "gemini-weekly":{"remaining_fraction":0.94,"reset_time":"\(geminiWeeklyReset)","reset_in_seconds":603347},
         "3p-5h":{"remaining_fraction":1,"reset_time":"\(Self.epoch)","reset_in_seconds":0},
         "3p-weekly":{"remaining_fraction":1,"reset_time":"\(Self.epoch)","reset_in_seconds":0}}}
        """
        try Data(json.utf8).write(to: url)
        try FileManager.default.setAttributes([.modificationDate: mtime], ofItemAtPath: url.path)
    }

    /// 旧版本写下的缓存文件原样：3p 两个窗口的 `resetsAt` 是 1970。
    func writeOldDiskRecord(base: URL, storedAt: Date, geminiReset: Date) throws {
        let json = """
        {"fetchedAt":"\(self.iso(storedAt))","fetchedBy":"aiusage:1","lastAttemptAt":"\(self.iso(storedAt))",
         "plan":"Google AI Pro","provider":"antigravity","source":"antigravity.cli-https","storedAt":"\(self.iso(storedAt))",
         "windows":[
          {"group":"Gemini","id":"antigravity.gemini-5h","kind":"session","resetsAt":"\(self.iso(geminiReset))",
           "title":"Gemini 5-hour","usedPercent":22,"windowSeconds":18000},
          {"group":"Gemini","id":"antigravity.gemini-weekly","kind":"weekly","resetsAt":"\(self.iso(geminiReset.addingTimeInterval(86400)))",
           "title":"Gemini weekly","usedPercent":6,"windowSeconds":604800},
          {"group":"Claude/GPT","id":"antigravity.3p-5h","kind":"session","resetsAt":"\(Self.epoch)",
           "title":"Claude/GPT 5-hour","usedPercent":0,"windowSeconds":18000},
          {"group":"Claude/GPT","id":"antigravity.3p-weekly","kind":"weekly","resetsAt":"\(Self.epoch)",
           "title":"Claude/GPT weekly","usedPercent":0,"windowSeconds":604800}]}
        """
        let url = SharedCache.cacheFileURL(for: .antigravity, baseDirectory: base)
        try Data(json.utf8).write(to: url)
    }

    @Test func impossibleResetTimesBecomeNil() throws {
        #expect(UsageWindow.plausibleResetDate(nil) == nil)
        #expect(UsageWindow.plausibleResetDate(Date(timeIntervalSince1970: 0)) == nil)
        #expect(UsageWindow.plausibleResetDate(Date(timeIntervalSince1970: -1)) == nil)
        #expect(UsageWindow.plausibleResetDate(Date(timeIntervalSince1970: 946_684_799)) == nil)
        let real = Date(timeIntervalSince1970: 1_790_000_000)
        #expect(UsageWindow.plausibleResetDate(real) == real)

        // 解码出来的窗口：1970 变 nil，isPastReset 为 false；真实时间原样保留。
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let decoded = try decoder.decode([UsageWindow].self, from: Data("""
        [{"id":"a","title":"a","kind":"session","resetsAt":"\(Self.epoch)","windowSeconds":18000},
         {"id":"b","title":"b","kind":"session","resetsAt":"\(self.iso(real))","windowSeconds":18000}]
        """.utf8))
        #expect(decoded[0].resetsAt == nil)
        #expect(decoded[0].isPastReset() == false)
        #expect(decoded[1].resetsAt == real)
    }

    @Test func agyReportTurnsEpochIntoNil() throws {
        let report = """
        {"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[
          {"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.78,"reset_time":"2026-11-30T18:35:41Z"}]},
          {"name":"Claude and GPT models","buckets":[
            {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"\(Self.epoch)"},
            {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"\(Self.epoch)"}]}]}}}
        """
        let windows = try AntigravityProbe.parseReport(Data(report.utf8), now: Date()).windows
        #expect(windows.map(\.id) == ["antigravity.gemini-5h", "antigravity.3p-5h", "antigravity.3p-weekly"])
        #expect(windows[0].resetsAt != nil)
        #expect(windows[1].resetsAt == nil)
        #expect(windows[2].resetsAt == nil)
    }

    @Test func statusLineGateAcceptsEpochButStillRejectsRealPastReset() throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }
        let now = Date()
        let url = base.appendingPathComponent("statusline.json")

        try self.writeStatusLine(
            to: url, mtime: now.addingTimeInterval(-10),
            gemini5hReset: self.iso(now.addingTimeInterval(3600)),
            geminiWeeklyReset: self.iso(now.addingTimeInterval(86400)))
        switch SharedCache.evaluateAntigravityStatusLine(maxAge: 240, fileURL: url, now: now) {
        case let .hit(usage, _, _):
            #expect(usage.windows.count == 4)
            #expect(usage.window(id: "antigravity.3p-5h")?.resetsAt == nil)
            #expect(usage.window(id: "antigravity.3p-weekly")?.resetsAt == nil)
            #expect(usage.window(id: "antigravity.3p-5h")?.usedPercent == 0)
            #expect(usage.window(id: "antigravity.gemini-5h")?.resetsAt != nil)
        case let .miss(reason):
            Issue.record("epoch 重置时间不该让状态行落空：\(reason)")
        }

        // 真实的、已经过去的重置时间照样整份拒绝。
        try self.writeStatusLine(
            to: url, mtime: now.addingTimeInterval(-10),
            gemini5hReset: self.iso(now.addingTimeInterval(-5)),
            geminiWeeklyReset: self.iso(now.addingTimeInterval(86400)))
        guard case let .miss(reason) = SharedCache.evaluateAntigravityStatusLine(maxAge: 240, fileURL: url, now: now) else {
            Issue.record("已过的真实重置时间必须拒绝")
            return
        }
        #expect(reason == "reset_passed(antigravity.gemini-5h)")
    }

    @Test func oldDiskRecordWithEpochIsReadBackAsNilAndPassesBothGates() async throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }
        let now = Date()
        let storedAt = now.addingTimeInterval(-600)
        try self.writeOldDiskRecord(base: base, storedAt: storedAt, geminiReset: now.addingTimeInterval(3600))

        let record = SharedCache.readRecord(for: .antigravity, baseDirectory: base)
        #expect(record?.windows.count == 4)
        #expect(record?.windows.first { $0.id == "antigravity.3p-5h" }?.resetsAt == nil)
        #expect(record?.windows.first { $0.id == "antigravity.3p-weekly" }?.resetsAt == nil)
        #expect(record?.windows.first { $0.id == "antigravity.gemini-5h" }?.resetsAt != nil)

        // 闲置门控：不再因 3p 窗口报 reset_passed，而是复用缓存；下次重置按 Gemini 的真实时间算。
        switch SharedCache.evaluateIdleAntigravityCache(record, maxAge: 240, activityURLs: [], now: now) {
        case let .reuse(_, _, _, _, nextResetIn):
            #expect(abs((nextResetIn ?? 0) - 3600) < 2)
        case let .bypass(reason):
            Issue.record("epoch 重置时间不该穿透闲置门控：\(reason)")
        }

        // 普通新鲜度判定（规则 3）也不把 1970 当成刚重置。
        // 落盘的时间去掉了小数秒，age 不是正好 600，只比较结论。
        guard case let .fresh(_, suppressed) = SharedCache.evaluate(record, maxAge: 3600, now: now) else {
            Issue.record("epoch 重置时间不该让缓存判为过期")
            return
        }
        #expect(suppressed == nil)

        // 端到端：状态行不存在、缓存是旧版本写的，轮询一次不启动 agy。
        let cliCalls = Counter()
        let usage = try await AIUsage.fetchCoordinated(
            .antigravity,
            maxAge: 240,
            timeout: 20,
            baseDirectory: base,
            statusLineURL: base.appendingPathComponent("missing-statusline.json"),
            antigravityActivityURLs: [],
            liveFetcher: {
                await cliCalls.increment()
                return ProviderUsage(
                    provider: .antigravity, plan: nil, accountEmail: nil,
                    windows: [], fetchedAt: Date(), source: "antigravity.cli-https")
            })
        #expect(await cliCalls.value() == 0)
        #expect(usage.window(id: "antigravity.3p-5h")?.resetsAt == nil)
        let log = try String(contentsOf: base.appendingPathComponent("logs/usage.log"), encoding: .utf8)
        #expect(log.contains("IDLE_REUSE"))
        #expect(!log.contains("reset_passed"))
    }

    @Test func thirdPartyWindowWithRealLookingPastResetIsIgnoredByEveryDecision() throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }
        let now = Date()
        let pastReset = self.iso(now.addingTimeInterval(-60))

        // 状态行：3p 两个桶 60 秒前「重置」，Gemini 都在未来 -> 仍然命中，3p 照样出现在结果里。
        let url = base.appendingPathComponent("statusline.json")
        let json = """
        {"plan_tier":"Google AI Pro","quota":{
         "gemini-5h":{"remaining_fraction":0.78,"reset_time":"\(self.iso(now.addingTimeInterval(3600)))"},
         "gemini-weekly":{"remaining_fraction":0.94,"reset_time":"\(self.iso(now.addingTimeInterval(86400)))"},
         "3p-5h":{"remaining_fraction":0.5,"reset_time":"\(pastReset)"},
         "3p-weekly":{"remaining_fraction":0.9,"reset_time":"\(pastReset)"}}}
        """
        try Data(json.utf8).write(to: url)
        try FileManager.default.setAttributes([.modificationDate: now.addingTimeInterval(-10)], ofItemAtPath: url.path)
        switch SharedCache.evaluateAntigravityStatusLine(maxAge: 240, fileURL: url, now: now) {
        case let .hit(usage, _, _):
            #expect(usage.windows.count == 4)
            #expect(usage.window(id: "antigravity.3p-5h")?.usedPercent == 50)
            #expect(usage.window(id: "antigravity.3p-5h")?.resetsAt != nil)
        case let .miss(reason):
            Issue.record("3p 桶的重置时间不该让状态行落空：\(reason)")
        }

        // 缓存记录：3p 两个窗口的重置时间在 storedAt 之后、now 之前（规则 3 本来会判「刚重置」）。
        let storedAt = now.addingTimeInterval(-600)
        let windows = [
            UsageWindow(id: "antigravity.gemini-5h", title: "Gemini 5-hour", group: "Gemini", kind: .session,
                        usedPercent: 22, resetsAt: now.addingTimeInterval(3600), windowSeconds: 18000),
            UsageWindow(id: "antigravity.gemini-weekly", title: "Gemini weekly", group: "Gemini", kind: .weekly,
                        usedPercent: 6, resetsAt: now.addingTimeInterval(86400), windowSeconds: 604_800),
            UsageWindow(id: "antigravity.3p-5h", title: "Claude/GPT 5-hour", group: "Claude/GPT", kind: .session,
                        usedPercent: 50, resetsAt: now.addingTimeInterval(-60), windowSeconds: 18000),
            UsageWindow(id: "antigravity.3p-weekly", title: "Claude/GPT weekly", group: "Claude/GPT", kind: .weekly,
                        usedPercent: 10, resetsAt: now.addingTimeInterval(-60), windowSeconds: 604_800),
        ]
        SharedCache.writeSuccess(
            ProviderUsage(provider: .antigravity, plan: "Google AI Pro", accountEmail: nil,
                          windows: windows, fetchedAt: storedAt, source: "antigravity.cli-https"),
            now: storedAt, baseDirectory: base)
        let record = SharedCache.readRecord(for: .antigravity, baseDirectory: base)
        #expect(record?.windows.count == 4) // 3p 照样写进缓存文件

        switch SharedCache.evaluateIdleAntigravityCache(record, maxAge: 240, activityURLs: [], now: now) {
        case let .reuse(_, _, _, _, nextResetIn):
            #expect(abs((nextResetIn ?? 0) - 3600) < 2)
        case let .bypass(reason):
            Issue.record("3p 窗口不该穿透闲置门控：\(reason)")
        }

        guard case let .fresh(_, suppressed) = SharedCache.evaluate(record, maxAge: 3600, now: now) else {
            Issue.record("3p 窗口不该让缓存判为刚重置")
            return
        }
        #expect(suppressed == nil)
    }

    @Test func realPastResetStillCountsAsPassed() throws {
        let base = self.makeTempDir()
        defer { try? FileManager.default.removeItem(at: base) }
        let now = Date()
        let storedAt = now.addingTimeInterval(-600)
        // Gemini 5 小时窗口在 5 秒前重置，3p 仍是 1970：拦下来的必须是 Gemini，不是 3p。
        try self.writeOldDiskRecord(base: base, storedAt: storedAt, geminiReset: now.addingTimeInterval(-5))
        let record = SharedCache.readRecord(for: .antigravity, baseDirectory: base)

        #expect(record?.windows.first { $0.id == "antigravity.gemini-5h" }?.isPastReset(at: now) == true)
        guard case let .bypass(reason) = SharedCache.evaluateIdleAntigravityCache(
            record, maxAge: 240, activityURLs: [], now: now)
        else {
            Issue.record("已过的真实重置时间必须穿透闲置门控")
            return
        }
        #expect(reason == "reset_passed(window=antigravity.gemini-5h)")
        #expect(SharedCache.evaluate(record, maxAge: 3600, now: now) == .stale(reason: "window_reset(antigravity.gemini-5h)"))
    }
}

// MARK: - Claude：get_usage 控制请求（ClaudeProbe）

struct ClaudeProbeTests {
    /// 结构取自 2026-12-01 claude 2.1.333 的真实回答，数值和账号相关字段已替换。
    static let reply = """
    {"type":"system","subtype":"init","session_id":"s"}
    {"type":"control_response","response":{"subtype":"success","request_id":"aiusage","response":{"subscription_type":"max","rate_limits_available":true,"behaviors":null,"session":{},"rate_limits":{"five_hour":{"utilization":22,"resets_at":"2026-12-01T04:00:00.648483+00:00"},"seven_day":{"utilization":50,"resets_at":"2026-12-02T21:00:00.648503+00:00"},"model_scoped":[{"display_name":"Fable","utilization":18,"resets_at":"2026-12-02T20:59:59.648668+00:00"}],"tangelo":null,"amber_cistern":null}}}}
    """

    @Test func parsesReplyIntoTheSameWindowIdsAsBefore() throws {
        let reply = try ClaudeProbe.parseReply(Data(Self.reply.utf8))
        let at = Date(timeIntervalSince1970: 1_796_000_000)
        let usage = try ClaudeProbe.usage(
            rateLimits: reply.rateLimits, plan: ClaudeProbe.planName(reply.subscriptionType),
            fetchedAt: at, source: ClaudeProbe.source, requireModelRows: false)
        #expect(usage.plan == "Max")
        #expect(usage.source == "claude.get-usage")
        #expect(usage.fetchedAt == at)
        #expect(usage.windows.map(\.id) == ["claude.session", "claude.weekly", "claude.weekly.fable"])
        #expect(usage.windows.map(\.title) == ["5-hour", "Weekly", "Fable only"])
        #expect(usage.window(id: "claude.weekly.fable")?.group == "Fable")
        #expect(usage.window(id: "claude.session")?.usedPercent == 22)
        #expect(usage.window(id: "claude.session")?.windowSeconds == 18000)
        #expect(usage.window(id: "claude.weekly")?.kind == .weekly)
        let reset = try #require(usage.window(id: "claude.session")?.resetsAt)
        #expect(abs(reset.timeIntervalSince1970 - 1_796_097_600.648483) < 0.001)
    }

    @Test func modelRowsComeFromLimitsWhenModelScopedIsMissing() throws {
        // claude 自己的缓存（~/.claude.json）里没有 model_scoped，只有 limits。
        let cache: [String: Any] = [
            "five_hour": ["utilization": 5, "resets_at": "2026-12-01T04:00:00+00:00"],
            "seven_day": ["utilization": 40, "resets_at": "2026-12-02T21:00:00+00:00"],
            "limits": [
                ["kind": "session", "percent": 5, "resets_at": "2026-12-01T04:00:00+00:00"],
                ["kind": "weekly_scoped", "percent": 9, "resets_at": "2026-12-02T20:59:59+00:00",
                 "scope": ["model": ["display_name": "Opus 4"]]],
            ],
        ]
        let usage = try ClaudeProbe.usage(
            rateLimits: cache, plan: nil, fetchedAt: Date(), source: ClaudeProbe.cacheSource, requireModelRows: true)
        #expect(usage.windows.map(\.id) == ["claude.session", "claude.weekly", "claude.weekly.opus-4"])
        #expect(usage.window(id: "claude.weekly.opus-4")?.usedPercent == 9)
    }

    @Test func cacheWithoutAnyModelRowsIsNotTrusted() {
        let cache: [String: Any] = [
            "five_hour": ["utilization": 5, "resets_at": "2026-12-01T04:00:00+00:00"],
            "seven_day": ["utilization": 40, "resets_at": "2026-12-02T21:00:00+00:00"],
        ]
        #expect(throws: AIUsageError.self) {
            try ClaudeProbe.usage(
                rateLimits: cache, plan: nil, fetchedAt: Date(), source: ClaudeProbe.cacheSource,
                requireModelRows: true)
        }
        // 启动 claude 拿到的回答不要求一定有单模型额度（有的套餐就是没有）。
        #expect((try? ClaudeProbe.usage(
            rateLimits: cache, plan: nil, fetchedAt: Date(), source: ClaudeProbe.source,
            requireModelRows: false))?.windows.count == 2)
    }

    @Test func anyModelTurnIsAFailureNotAResult() {
        let turn = Self.reply + "\n" + #"{"type":"assistant","message":{"model":"claude-fable-5-2","content":[]}}"#
        #expect(throws: AIUsageError.self) { try ClaudeProbe.parseReply(Data(turn.utf8)) }
        let result = Self.reply + "\n" + #"{"type":"result","subtype":"success","num_turns":1}"#
        #expect(throws: AIUsageError.self) { try ClaudeProbe.parseReply(Data(result.utf8)) }
        let synthetic = Self.reply + "\n" + #"{"type":"assistant","message":{"model":"<synthetic>"}}"#
        #expect((try? ClaudeProbe.parseReply(Data(synthetic.utf8))) != nil)
    }

    @Test func noPlanLimitsIsAFailure() {
        let none = #"{"type":"control_response","response":{"subtype":"success","request_id":"aiusage","response":{"rate_limits_available":false,"rate_limits":null}}}"#
        #expect(throws: AIUsageError.self) { try ClaudeProbe.parseReply(Data(none.utf8)) }
        let other = #"{"type":"control_response","response":{"subtype":"success","request_id":"someone-else","response":{"rate_limits_available":true,"rate_limits":{}}}}"#
        #expect(throws: AIUsageError.self) { try ClaudeProbe.parseReply(Data(other.utf8)) }
    }

    @Test func claudeCacheIsOnlyTrustedForTheSignedInAccount() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("aiusage-claude-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent(".claude.json")
        func write(cacheAccount: String, signedIn: String) throws {
            let json = """
            {"oauthAccount":{"accountUuid":"\(signedIn)"},
             "cachedUsageUtilization":{"fetchedAtMs":1796000000000,"accountUuid":"\(cacheAccount)",
              "utilization":{"five_hour":{"utilization":1,"resets_at":"2026-12-01T04:00:00.1+00:00"},
                             "seven_day":{"utilization":2,"resets_at":"2026-12-02T21:00:00.2+00:00"}}}}
            """
            try Data(json.utf8).write(to: url)
        }
        try write(cacheAccount: "a", signedIn: "a")
        let cache = try #require(ClaudeProbe.readClaudeCache(configURL: url))
        #expect(cache.fetchedAt == Date(timeIntervalSince1970: 1_796_000_000))
        try write(cacheAccount: "a", signedIn: "b")
        #expect(ClaudeProbe.readClaudeCache(configURL: url) == nil)
        #expect(ClaudeProbe.claudeConfigURL(environment: ["CLAUDE_CONFIG_DIR": "/x"]).path == "/x/.claude.json")
    }

    @Test func sameReadingComparesExactResetTimes() {
        let a: [String: Any] = ["five_hour": ["resets_at": "t1.648483"], "seven_day": ["resets_at": "t2"]]
        let b: [String: Any] = ["five_hour": ["resets_at": "t1.826931"], "seven_day": ["resets_at": "t2"]]
        #expect(ClaudeProbe.sameReading(a, a))
        #expect(!ClaudeProbe.sameReading(a, b))
    }

    @Test func childEnvironmentSkipsWhatItCanAndKeepsFreshReads() {
        let env = ClaudeProbe.childEnvironment(from: [
            "PATH": "/bin", "CLAUDECODE": "1", "ANTHROPIC_API_KEY": "k",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        ])
        #expect(env["PATH"] == "/bin")
        #expect(env["CLAUDECODE"] == nil)
        #expect(env["ANTHROPIC_API_KEY"] == nil)
        #expect(env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] == nil)
        #expect(env["DISABLE_TELEMETRY"] == "1")
        #expect(env["DISABLE_AUTOUPDATER"] == "1")
        #expect(ClaudeProbe.arguments.contains("--disable-slash-commands"))
        #expect(ClaudeProbe.requestLine.contains("\"skip_behaviors\":true"))
    }

    @Test func slugsMatchTheOldIds() {
        #expect(ClaudeProbe.slug("Fable") == "fable")
        #expect(ClaudeProbe.slug("Opus 4") == "opus-4")
        #expect(ClaudeProbe.slug("Sonnet 4.5") == "sonnet-4-5")
        #expect(ClaudeProbe.planName("pro") == "Pro")
        #expect(ClaudeProbe.planName(nil) == nil)
    }
}

// MARK: - Antigravity（agy usage）与 Grok（grok agent stdio）

struct AntigravityProbeTests {
    /// 结构取自 2026-12-01 agy 1.5.20 的真实输出，数值和说明文字已替换。
    static let report = """
    {"conversation_id":"","status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},
     "command":{"name":"usage","data":{"groups":[
      {"name":"Gemini Models","buckets":[
        {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.3472771942615509,"reset_time":"2026-12-03T22:00:40Z"},
        {"id":"gemini-5h","window":"5h","remaining_fraction":0.9241616725921631,"reset_time":"2026-12-01T04:30:04Z"},
        {"id":"gemini-argon-wtu-weekly","window":"weekly","remaining_fraction":0.5,"reset_time":"2026-12-03T22:00:40Z"}]},
      {"name":"Claude and GPT models","buckets":[
        {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
        {"id":"new-bucket","window":"weekly","remaining_fraction":0.25,"reset_time":"2026-12-03T22:00:40Z"}]}]}}}
    """

    @Test func reportMapsToTheExistingIdsAndTitles() throws {
        let u = try AntigravityProbe.parseReport(Data(Self.report.utf8), now: Date())
        #expect(u.source == "antigravity.cli")
        #expect(u.plan == nil)
        #expect(u.window(id: "antigravity.gemini-weekly")?.usedPercent == 65)
        #expect(u.window(id: "antigravity.gemini-5h")?.usedPercent == 8)
        #expect(u.window(id: "antigravity.gemini-5h")?.title == "Gemini 5-hour")
        #expect(u.window(id: "antigravity.argon-weekly")?.group == "Gemini 4 Argon")
        #expect(u.window(id: "antigravity.3p-5h")?.group == "Claude/GPT")
        #expect(u.window(id: "antigravity.new-bucket")?.title == "Claude/GPT weekly")
        #expect(u.window(id: "antigravity.new-bucket")?.usedPercent == 75)
    }

    @Test func modelTurnsAndFailuresAreErrors() {
        let turn = #"{"status":"SUCCESS","num_turns":1,"command":{"name":"usage","data":{"groups":[]}}}"#
        #expect(throws: AIUsageError.self) { try AntigravityProbe.parseReport(Data(turn.utf8), now: Date()) }
        let signedOut = #"{"status":"ERROR","response":"Please sign in"}"#
        #expect(throws: AIUsageError.self) { try AntigravityProbe.parseReport(Data(signedOut.utf8), now: Date()) }
        let empty = #"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[]}}}"#
        #expect(throws: AIUsageError.self) { try AntigravityProbe.parseReport(Data(empty.utf8), now: Date()) }
    }

    /// 假的 agy：只认真正的 agy 接受的参数顺序（agy 1.5.22 遇到 `usage --json --log-file …` 会以退出码 2 结束）；
    /// 旁边有 `signed-out` 文件时，照没登录的 `agy usage` 那样：标准输出什么都没有，标准错误打一句，以退出码 1 结束。
    /// 真的 agy 是打完那句立即退出；这里先关掉标准输出、0.2 秒后才打那句，顺序更难，只读到标准输出 EOF 就停的读法每次都会漏掉。
    static func fakeAgy(in dir: URL) throws -> [String: String] {
        let script = """
        #!/bin/sh
        here=$(dirname "$0")
        if [ $# -ne 6 ] || [ "$1" != --log-file ] || [ "$3" != --print-timeout ] || [ "$5" != usage ] || [ "$6" != --json ]; then
          echo "Error: flags provided but not defined: $*" >&2; exit 2
        fi
        if [ -f "$here/signed-out" ]; then
          exec 1>&-; sleep 0.2
          echo 'Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.' >&2; exit 1
        fi
        cat "$here/report.json"

        """
        let agy = dir.appendingPathComponent("agy")
        try script.write(to: agy, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: agy.path)
        try Self.report.write(to: dir.appendingPathComponent("report.json"), atomically: true, encoding: .utf8)
        return ["PATH": "\(dir.path):/usr/bin:/bin"]
    }

    @Test func fetchRunsAgyUsageAndTellsSignedOutFromStderr() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("aiusage-agyusage-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let env = try Self.fakeAgy(in: dir)
        let u = try await AntigravityProbe.fetch(environment: env, timeout: 10)
        #expect(u.window(id: "antigravity.gemini-5h")?.usedPercent == 8)
        try Data().write(to: dir.appendingPathComponent("signed-out"))
        for _ in 0..<5 {
            do {
                _ = try await AntigravityProbe.fetch(environment: env, timeout: 10)
                Issue.record("a signed-out agy gave a reading")
            } catch let error as AIUsageError {
                #expect(error.message == "agy is signed out")
            }
        }
    }
}

struct GrokProbeTests {
    @Test func billingAnswerBecomesTheWeeklyWindow() throws {
        // grok 1.0.92，2026-12-01 的真实回答（数值已替换）。
        let out = """
        {"jsonrpc":"2.0","id":0,"result":{}}
        {"jsonrpc":"2.0","method":"_x.ai/announcements/update","params":{}}
        {"jsonrpc":"2.0","id":1,"result":{"config":{"creditUsagePercent":19.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-11-24T02:41:47.979+00:00","end":"2026-12-01T02:41:47.979+00:00"},"prepaidBalance":{"val":0}},"subscription_tier":"SuperGrok"}}
        """
        let answer = try #require(GrokProbe.answer(in: Data(out.utf8)))
        let u = try GrokProbe.parseBilling(try #require(answer["result"] as? [String: Any]), now: Date())
        #expect(u.plan == "SuperGrok")
        #expect(u.source == "grok.cli")
        #expect(u.windows.map(\.id) == ["grok.weekly"])
        #expect(u.windows[0].title == "Weekly")
        #expect(u.windows[0].usedPercent == 19)
        #expect(u.windows[0].windowSeconds == 604_800)
        #expect(abs((u.windows[0].resetsAt?.timeIntervalSince1970 ?? 0) - 1_796_092_907.979) < 0.01)
        #expect(throws: AIUsageError.self) { try GrokProbe.parseBilling(["config": [String: Any]()], now: Date()) }
    }
}

// MARK: - agy 账号（AgyAccount）：状态行和缓存只认当前账号

struct AgyAccountTests {
    static let a = "user@example.com"
    static let b = "other@example.com"

    func tempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("aiusage-agy-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    @Test func tagIsTheSameDigestAsRust() {
        // python3: hashlib.sha256(" User@Example.com ".strip().lower().encode()).hexdigest()[:16]
        #expect(AgyAccount.tag(email: " User@Example.com ") == "b4c9a289323b21a0")
        #expect(AgyAccount.tag(email: Self.a) == AgyAccount.tag(email: "USER@example.com"))
        #expect(AgyAccount.tag(email: Self.a) != AgyAccount.tag(email: Self.b))
    }

    @Test func lastAuthTakesTheLatestLineAndItsTime() throws {
        let log = """
        I1201 09:27:53.847105      39 server.go:2812] Starting language server process with pid 11032
        I1201 09:27:53.911750       1 server_oauth.go:221] applyAuthResult: email=\(Self.b), authMethod=consumer, quotaProject=
        I1201 11:02:00.000001       1 server_oauth.go:221] applyAuthResult: email=\(Self.a), authMethod=consumer, quotaProject=
        """
        let modified = try #require(ISO8601DateFormatter().date(from: "2026-12-01T06:00:00Z"))
        let auth = try #require(AgyAccount.lastAuth(in: log, fileModified: modified))
        #expect(auth.tag == AgyAccount.tag(email: Self.a))
        #expect(Calendar(identifier: .gregorian).component(.hour, from: auth.at) == 11)
        #expect(AgyAccount.lastAuth(in: "nothing here", fileModified: modified) == nil)
    }

    @Test func currentIsTheMostRecentLoginAcrossRecentLogs() throws {
        let dir = try self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        // 一个长时间运行的会话（日志最近还在写，但登录行很早），和一个后来启动、登录了另一个账号的。
        try Data("I1201 08:00:00.000000 1 x.go:1] applyAuthResult: email=\(Self.b), authMethod=consumer\n".utf8)
            .write(to: dir.appendingPathComponent("cli-20261127_093414.log"))
        try Data("I1201 12:21:30.678628 1 x.go:1] applyAuthResult: email=\(Self.a), authMethod=consumer\n".utf8)
            .write(to: dir.appendingPathComponent("cli-20261201_122130.log"))
        try Data("unrelated".utf8).write(to: dir.appendingPathComponent("other.txt"))
        #expect(AgyAccount.current(logDirectory: dir) == AgyAccount.tag(email: Self.a))
        #expect(AgyAccount.current(logDirectory: dir.appendingPathComponent("missing")) == nil)
    }

    func statusLine(email: String, in dir: URL) throws -> URL {
        let reset = ISO8601DateFormatter().string(from: Date().addingTimeInterval(3600))
        let url = dir.appendingPathComponent("sl.json")
        try Data("""
        {"email":"\(email)","plan_tier":"Google AI Pro","quota":{
          "gemini-5h":{"remaining_fraction":0.9,"reset_time":"\(reset)"},
          "gemini-weekly":{"remaining_fraction":0.5,"reset_time":"\(reset)"}}}
        """.utf8).write(to: url)
        return url
    }

    @Test func statusLineFromAnotherAccountIsNotUsed() throws {
        let dir = try self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = try self.statusLine(email: Self.b, in: dir)
        let current = AgyAccount.tag(email: Self.a)
        guard case let .miss(reason) = SharedCache.evaluateAntigravityStatusLine(
            currentAccountTag: current, fileURL: url) else { Issue.record("should miss"); return }
        #expect(reason == "other_account")
        // 当前账号不知道时，退而和缓存里的账号比。
        guard case .miss = SharedCache.evaluateAntigravityStatusLine(cachedAccountTag: current, fileURL: url)
        else { Issue.record("should miss"); return }
        // 是当前账号：用，并且记下它的账号标识（不是邮箱）。
        guard case let .hit(usage, _, _) = SharedCache.evaluateAntigravityStatusLine(
            currentAccountTag: AgyAccount.tag(email: Self.b), fileURL: url) else { Issue.record("should hit"); return }
        #expect(usage.accountTag == AgyAccount.tag(email: Self.b))
        // 两边都不知道：按原来的规则用。
        guard case .hit = SharedCache.evaluateAntigravityStatusLine(fileURL: url) else { Issue.record("should hit"); return }
    }

    @Test func idleReuseStopsAfterAnAccountSwitch() {
        let now = Date()
        var record = SharedCache.DiskRecord(
            provider: .antigravity, plan: nil,
            windows: [UsageWindow(id: "antigravity.gemini-5h", title: "Gemini 5-hour", group: "Gemini", kind: .session,
                                  usedPercent: 1, resetsAt: now.addingTimeInterval(600), windowSeconds: 18000)],
            fetchedAt: now.addingTimeInterval(-60), storedAt: now.addingTimeInterval(-60), source: "antigravity.cli")
        let a = AgyAccount.tag(email: Self.a), b = AgyAccount.tag(email: Self.b)
        guard case let .bypass(unknown) = SharedCache.evaluateIdleAntigravityCache(
            record, maxAge: 180, activityURLs: [], currentAccountTag: a, now: now) else { Issue.record("bypass"); return }
        #expect(unknown == "account_unknown")
        record.accountTag = b
        guard case let .bypass(switched) = SharedCache.evaluateIdleAntigravityCache(
            record, maxAge: 180, activityURLs: [], currentAccountTag: a, now: now) else { Issue.record("bypass"); return }
        #expect(switched == "account_switched")
        record.accountTag = a
        guard case .reuse = SharedCache.evaluateIdleAntigravityCache(
            record, maxAge: 180, activityURLs: [], currentAccountTag: a, now: now) else { Issue.record("reuse"); return }
        guard case .reuse = SharedCache.evaluateIdleAntigravityCache(
            record, maxAge: 180, activityURLs: [], currentAccountTag: nil, now: now) else { Issue.record("reuse"); return }
    }

    @Test func accountTagIsStoredButNeverTheEmail() throws {
        let base = try self.tempDir()
        defer { try? FileManager.default.removeItem(at: base) }
        var usage = ProviderUsage(provider: .antigravity, plan: nil, accountEmail: nil,
                                  windows: [], fetchedAt: Date(), source: "antigravity.cli")
        usage.accountTag = AgyAccount.tag(email: Self.a)
        SharedCache.writeSuccess(usage, baseDirectory: base)
        let text = try String(contentsOf: SharedCache.cacheFileURL(for: .antigravity, baseDirectory: base), encoding: .utf8)
        #expect(text.contains("\"accountTag\" : \"\(AgyAccount.tag(email: Self.a))\""))
        #expect(!text.contains("@"))
        #expect(SharedCache.readRecord(for: .antigravity, baseDirectory: base)?.accountTag == AgyAccount.tag(email: Self.a))
        // 应用解码 ProviderUsage 时看不到它。
        let encoded = try JSONEncoder().encode(usage)
        #expect(!String(decoding: encoded, as: UTF8.self).contains("accountTag"))
    }
}
