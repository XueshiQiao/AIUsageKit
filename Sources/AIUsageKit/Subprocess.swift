import Darwin
import Foundation

/// 启动各家命令行（`claude` / `agy` / `grok`）的子进程。
///
/// 不用 Foundation 的 `Process`，因为要两样它给不了的东西：
/// - **子进程自成一个进程组**（`POSIX_SPAWN_SETPGROUP`）：超时要停的不只是命令行本身，还有它启动的东西
///   （agy 内部会起一个 language server）。只停命令行本身，那些东西就成了孤儿进程。`ChildReaper` 兜底时也按组清理。
/// - **不继承任何多余的文件描述符**（`POSIX_SPAWN_CLOEXEC_DEFAULT`）：锁文件之类的描述符绝不能漏进子进程。
///
/// 停止时先对整组发 SIGTERM，2 秒后还在才 SIGKILL：中途强杀 `claude` 可能打断它正在为用户刷新登录凭证。
/// 按完整路径启动（调用方先在 PATH 里找好），不让 posix_spawnp 逐个目录去试。
///
/// Rust 版的对应物是 `rust/src/child.rs`。
final class Subprocess: @unchecked Sendable {
    let pid: pid_t
    private var stdinFD: Int32
    private let stdoutFD: Int32
    private let stderrFD: Int32
    private let lock = NSLock()
    private var reaped = false

    private init(pid: pid_t, stdinFD: Int32, stdoutFD: Int32, stderrFD: Int32) {
        self.pid = pid
        self.stdinFD = stdinFD
        self.stdoutFD = stdoutFD
        self.stderrFD = stderrFD
    }

    deinit {
        for fd in [self.stdinFD, self.stdoutFD, self.stderrFD] where fd >= 0 {
            close(fd)
        }
    }

    struct LaunchError: Error {}

    /// - Parameters:
    ///   - withStdin: 要写标准输入时为 true；否则标准输入是 /dev/null。
    ///   - captureStderr: 要盯着标准错误看（agy 的登录提示）时为 true；否则丢到 /dev/null。
    static func launch(
        executable: String, arguments: [String], environment: [String: String], directory: String,
        withStdin: Bool, captureStderr: Bool
    ) throws -> Subprocess {
        var inPipe: [Int32] = [-1, -1], outPipe: [Int32] = [-1, -1], errPipe: [Int32] = [-1, -1]
        func closeAll() {
            for fd in inPipe + outPipe + errPipe where fd >= 0 { close(fd) }
        }
        guard pipe(&outPipe) == 0,
              !withStdin || pipe(&inPipe) == 0,
              !captureStderr || pipe(&errPipe) == 0
        else {
            closeAll()
            throw LaunchError()
        }
        // 父进程这一侧的描述符不能被以后启动的别的子进程继承。
        for fd in [inPipe[1], outPipe[0], errPipe[0]] where fd >= 0 {
            _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
        }

        var actions: posix_spawn_file_actions_t?
        posix_spawn_file_actions_init(&actions)
        defer { posix_spawn_file_actions_destroy(&actions) }
        if withStdin {
            posix_spawn_file_actions_adddup2(&actions, inPipe[0], 0)
        } else {
            posix_spawn_file_actions_addopen(&actions, 0, "/dev/null", O_RDONLY, 0)
        }
        posix_spawn_file_actions_adddup2(&actions, outPipe[1], 1)
        if captureStderr {
            posix_spawn_file_actions_adddup2(&actions, errPipe[1], 2)
        } else {
            posix_spawn_file_actions_addopen(&actions, 2, "/dev/null", O_WRONLY, 0)
        }
        posix_spawn_file_actions_addchdir_np(&actions, directory)

        var attr: posix_spawnattr_t?
        posix_spawnattr_init(&attr)
        defer { posix_spawnattr_destroy(&attr) }
        posix_spawnattr_setflags(&attr, Int16(POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_CLOEXEC_DEFAULT))
        posix_spawnattr_setpgroup(&attr, 0)

        let argv = ([executable] + arguments).map { strdup($0) } + [nil]
        let envp = environment.map { strdup("\($0.key)=\($0.value)") } + [nil]
        defer {
            for p in argv { free(p) }
            for p in envp { free(p) }
        }
        var pid: pid_t = 0
        let rc = posix_spawn(&pid, executable, &actions, &attr, argv, envp)
        // 子进程那一侧的描述符在父进程里关掉，否则子进程退出后父进程读不到 EOF。
        for fd in [inPipe[0], outPipe[1], errPipe[1]] where fd >= 0 { close(fd) }
        guard rc == 0 else {
            for fd in [inPipe[1], outPipe[0], errPipe[0]] where fd >= 0 { close(fd) }
            throw LaunchError()
        }
        return Subprocess(pid: pid, stdinFD: inPipe[1], stdoutFD: outPipe[0], stderrFD: errPipe[0])
    }

    func write(_ data: Data) {
        guard self.stdinFD >= 0 else { return }
        data.withUnsafeBytes { raw in
            var offset = 0
            while offset < raw.count {
                let n = Darwin.write(self.stdinFD, raw.baseAddress! + offset, raw.count - offset)
                if n <= 0 { break }
                offset += n
            }
        }
    }

    func closeStdin() {
        self.lock.lock()
        defer { self.lock.unlock() }
        if self.stdinFD >= 0 {
            close(self.stdinFD)
            self.stdinFD = -1
        }
    }

    enum ReadEnd {
        /// 标准输出读到 EOF（子进程关掉了它，一般就是退出了）。
        case eof
        /// `stopWhen` 说够了。
        case satisfied
        /// 标准错误里出现了 `abortPhrases` 里的某一句（子进程运行时，或者刚退出时）。
        case aborted
        case timedOut
    }

    /// 阻塞读标准输出（和标准错误），直到 EOF、`stopWhen` 返回 true、标准错误出现 `abortPhrases`（小写）里的某一句，或到截止时间。
    func read(
        until deadline: Date, abortPhrases: [String] = [], stopWhen: ((Data) -> Bool)? = nil
    ) -> (stdout: Data, end: ReadEnd) {
        var out = Data()
        var err = Data()
        var outOpen = true
        var errOpen = self.stderrFD >= 0
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while outOpen {
            let remaining = deadline.timeIntervalSinceNow
            if remaining <= 0 { return (out, .timedOut) }
            var fds = [pollfd(fd: self.stdoutFD, events: Int16(POLLIN), revents: 0)]
            if errOpen { fds.append(pollfd(fd: self.stderrFD, events: Int16(POLLIN), revents: 0)) }
            let rc = poll(&fds, nfds_t(fds.count), Int32(min(remaining, 0.25) * 1000) + 1)
            if rc < 0 {
                if errno == EINTR { continue }
                return (out, .eof)
            }
            if rc == 0 { continue }
            if fds[0].revents != 0 {
                let n = Darwin.read(self.stdoutFD, &buffer, buffer.count)
                if n > 0 {
                    out.append(buffer, count: n)
                    if let stopWhen, stopWhen(out) { return (out, .satisfied) }
                } else if n == 0 || errno != EINTR {
                    outOpen = false
                }
            }
            if errOpen, fds.count > 1, fds[1].revents != 0 {
                let n = Darwin.read(self.stderrFD, &buffer, buffer.count)
                if n > 0 {
                    err.append(buffer, count: n)
                    if Self.says(err, anyOf: abortPhrases) { return (out, .aborted) }
                } else if n == 0 || errno != EINTR {
                    errOpen = false
                }
            }
        }
        // `agy usage` 没登录时在标准错误打一句 "please sign in" 就退出：标准输出先到 EOF 时，那句话可能还在管道里没读。
        // 再给标准错误最多 1 秒读完（孙进程可能一直拿着它，所以不能等到它 EOF 为止）。
        if errOpen, !abortPhrases.isEmpty {
            let drainUntil = min(deadline, Date().addingTimeInterval(1))
            while errOpen {
                let remaining = drainUntil.timeIntervalSinceNow
                if remaining <= 0 { break }
                var fd = pollfd(fd: self.stderrFD, events: Int16(POLLIN), revents: 0)
                let rc = poll(&fd, 1, Int32(remaining * 1000) + 1)
                if rc < 0, errno == EINTR { continue }
                if rc <= 0 { break }
                let n = Darwin.read(self.stderrFD, &buffer, buffer.count)
                if n > 0 {
                    err.append(buffer, count: n)
                } else if n == 0 || errno != EINTR {
                    errOpen = false
                }
            }
            if Self.says(err, anyOf: abortPhrases) { return (out, .aborted) }
        }
        return (out, .eof)
    }

    private static func says(_ data: Data, anyOf phrases: [String]) -> Bool {
        guard !phrases.isEmpty else { return false }
        let text = String(decoding: data, as: UTF8.self).lowercased()
        return phrases.contains { text.contains($0) }
    }

    /// 等子进程自己退出（读完 EOF 之后调用），最多等到截止时间；没退出就整组停掉。
    func waitForExit(until deadline: Date) {
        while Date() < deadline {
            if self.tryReap() { return }
            usleep(20_000)
        }
        self.stop()
    }

    /// 整组 SIGTERM，2 秒后还在就整组 SIGKILL，然后回收。
    func stop() {
        _ = killpg(self.pid, SIGTERM)
        let deadline = Date().addingTimeInterval(2)
        while Date() < deadline {
            if self.tryReap() {
                _ = killpg(self.pid, SIGKILL)   // 组长走了，组里剩下的也一并停掉
                return
            }
            usleep(50_000)
        }
        _ = killpg(self.pid, SIGKILL)
        self.lock.lock()
        defer { self.lock.unlock() }
        if !self.reaped {
            var status: Int32 = 0
            _ = waitpid(self.pid, &status, 0)
            self.reaped = true
        }
    }

    private func tryReap() -> Bool {
        self.lock.lock()
        defer { self.lock.unlock() }
        if self.reaped { return true }
        var status: Int32 = 0
        let r = waitpid(self.pid, &status, WNOHANG)
        if r == self.pid || (r < 0 && errno == ECHILD) {
            self.reaped = true
            return true
        }
        return false
    }

    /// 在后台线程上做阻塞的事；当前任务被取消（超时）时整组停掉子进程，让阻塞的读马上返回。
    static func runBlocking<T: Sendable>(
        _ process: Subprocess, _ work: @Sendable @escaping () -> T
    ) async -> T {
        await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                DispatchQueue.global(qos: .utility).async {
                    continuation.resume(returning: work())
                }
            }
        } onCancel: {
            DispatchQueue.global().async { process.stop() }
        }
    }

    /// PATH 里第一个可执行的 `name`：就是用户自己运行的那一份。
    static func resolve(_ name: String, environment: [String: String]) -> String? {
        let path = environment["PATH"] ?? "/usr/bin:/bin"
        for dir in path.split(separator: ":") where !dir.isEmpty {
            let candidate = "\(dir)/\(name)"
            if FileManager.default.isExecutableFile(atPath: candidate) { return candidate }
        }
        return nil
    }

    /// 各家探测用的固定工作目录（`~/Library/Caches/AIUsageKit/<name>`）。
    static func probeDirectory(_ name: String) -> String {
        let dir = SharedCache.defaultBaseDirectoryURL.appendingPathComponent(name, isDirectory: true)
        UsageLogger.ensureDirectory(dir)
        return dir.path
    }
}
