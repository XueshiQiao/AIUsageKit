import CryptoKit
import Foundation

/// 每份 Antigravity 读数属于哪个账号。
///
/// agy 能登录多个 Google 账号并切换；`agy usage` 每次都是新启动的进程，所以报的总是 agy 最近一次登录的账号。
/// 是哪个账号，从 agy 写进我们给的 `--log-file` 里的 `applyAuthResult: email=…` 那一行读出来，记在快照上。
///
/// 账号只用**标识**表示：小写邮箱的 SHA-256 前 16 位十六进制。邮箱原文只在内存里停留，不写进缓存、日志或任何文件
/// （机主要求不拿邮箱当标识）。
///
/// Rust 版在 `rust/src/antigravity.rs`，规则必须一致。
enum AgyAccount {
    /// 同一个邮箱在 Swift 和 Rust 里算出同一个标识。
    static func tag(email: String) -> String {
        let normalized = email.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let digest = SHA256.hash(data: Data(normalized.utf8))
        return digest.prefix(8).map { String(format: "%02x", $0) }.joined()
    }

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
}
