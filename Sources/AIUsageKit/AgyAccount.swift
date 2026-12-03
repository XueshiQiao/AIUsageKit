import CryptoKit
import Foundation

/// agy 的「当前账号」，以及每份 Antigravity 读数属于哪个账号。
///
/// 为什么要有：agy 能登录多个 Google 账号并切换，但切换只影响之后新启动的 agy，已经在运行的会话还用旧账号
/// （机主 2026-12-01 说明）。状态行文件由正在运行的会话写，`agy usage` 是新启动的，于是两边会报出不同账号的额度
/// （实测：同一时刻一边周额度已用 65%、一边 30%，重置时间也不同）。不分账号的话，缓存里的数字会在两个账号之间来回跳。
///
/// 账号只用**标识**表示：小写邮箱的 SHA-256 前 16 位十六进制。邮箱原文只在内存里停留，不写进缓存、日志或任何文件
/// （机主要求不拿邮箱当标识）。agy 没有别的账号 ID：它的日志和状态行文件里能标识账号的只有邮箱。
///
/// 「当前账号」= agy 最近一次登录用的账号：agy 每次启动都在 `~/.gemini/antigravity-cli/log/cli-*.log` 里写一行
/// `applyAuthResult: email=…`，取最近修改过的几份日志里时间最新的那一行。读的是 agy 自己的日志，不碰任何登录凭证。
///
/// Rust 版在 `rust/src/antigravity.rs`，规则必须一致。
enum AgyAccount {
    /// 同一个邮箱在 Swift 和 Rust 里算出同一个标识。
    static func tag(email: String) -> String {
        let normalized = email.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let digest = SHA256.hash(data: Data(normalized.utf8))
        return digest.prefix(8).map { String(format: "%02x", $0) }.joined()
    }

    static var defaultLogDirectory: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".gemini/antigravity-cli/log", isDirectory: true)
    }

    /// 最近两天修改过的、最多 8 份日志就够了：agy 每次启动都会新写一份，正在运行的会话也会接着写自己那份。
    static let recentLogWindow: TimeInterval = 2 * 86400
    static let recentLogLimit = 8
    static let maxLogBytes = 8 * 1024 * 1024

    struct Auth: Equatable {
        /// 日志行的时间，换算成 Date（年份按文件修改时间推断）。
        let at: Date
        let tag: String
    }

    /// `I1201 12:21:30.678628     1 server_oauth.go:221] applyAuthResult: email=…, authMethod=…` 里最后一次登录。
    static func lastAuth(in text: String, fileModified: Date) -> Auth? {
        var last: Auth?
        let calendar = Calendar(identifier: .gregorian)
        let year = calendar.component(.year, from: fileModified)
        for line in text.split(separator: "\n", omittingEmptySubsequences: true) {
            guard let marker = line.range(of: "applyAuthResult: email=") else { continue }
            let rest = line[marker.upperBound...]
            let email = rest.prefix { $0 != "," && !$0.isWhitespace }
            guard !email.isEmpty, line.count > 21 else { continue }
            // glog 前缀：级别字母 + MMDD + 空格 + HH:MM:SS.微秒
            let chars = Array(line.prefix(21))
            let digits = { (r: Range<Int>) -> Int? in Int(String(chars[r])) }
            guard let month = digits(1..<3), let day = digits(3..<5), chars[5] == " ",
                  let hour = digits(6..<8), let minute = digits(9..<11), let second = digits(12..<14)
            else { continue }
            var parts = DateComponents(
                timeZone: .current, year: year, month: month, day: day, hour: hour, minute: minute, second: second)
            var date = calendar.date(from: parts)
            // 一月的文件里出现十二月的行：那是去年。
            if let d = date, d > fileModified.addingTimeInterval(86400) {
                parts.year = year - 1
                date = calendar.date(from: parts)
            }
            guard let date else { continue }
            if last == nil || date >= last!.at {
                last = Auth(at: date, tag: Self.tag(email: String(email)))
            }
        }
        return last
    }

    /// 一份日志里最后一次登录的账号标识（`agy --log-file … usage` 写的那份）。
    static func tag(inLogFile path: String) -> String? {
        let url = URL(fileURLWithPath: path)
        guard let data = try? Data(contentsOf: url), data.count <= Self.maxLogBytes else { return nil }
        let modified = (try? FileManager.default.attributesOfItem(atPath: path)[.modificationDate] as? Date) ?? Date()
        return Self.lastAuth(in: String(decoding: data, as: UTF8.self), fileModified: modified)?.tag
    }

    /// agy 最近一次登录用的账号标识；找不到（没有日志、日志里没有登录行）时为 nil，调用方按原来的规则走。
    static func current(logDirectory: URL = defaultLogDirectory, now: Date = Date()) -> String? {
        let fm = FileManager.default
        guard let names = try? fm.contentsOfDirectory(atPath: logDirectory.path) else { return nil }
        var recent: [(url: URL, modified: Date)] = []
        for name in names where name.hasPrefix("cli-") && name.hasSuffix(".log") {
            let url = logDirectory.appendingPathComponent(name)
            guard let modified = try? fm.attributesOfItem(atPath: url.path)[.modificationDate] as? Date,
                  now.timeIntervalSince(modified) <= Self.recentLogWindow
            else { continue }
            recent.append((url, modified))
        }
        recent.sort { $0.modified > $1.modified }
        var best: Auth?
        for file in recent.prefix(Self.recentLogLimit) {
            guard let data = try? Data(contentsOf: file.url), data.count <= Self.maxLogBytes,
                  let auth = Self.lastAuth(in: String(decoding: data, as: UTF8.self), fileModified: file.modified)
            else { continue }
            if best == nil || auth.at > best!.at { best = auth }
        }
        return best?.tag
    }
}
