// swift-tools-version: 6.2
import PackageDescription

// 没有第三方依赖：每家都只是启动它自己的命令行再解析结果（见 docs/investigation-provider-probes.md）。
// 2026-12 之前依赖 CodexBarCore（约 40 MB），git 历史里有。
let package = Package(
    name: "AIUsageKit",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "AIUsageKit", targets: ["AIUsageKit"]),
        .executable(name: "aiusage", targets: ["aiusage"]),
    ],
    targets: [
        .target(name: "AIUsageKit"),
        .executableTarget(
            name: "aiusage",
            dependencies: ["AIUsageKit"]),
        .testTarget(
            name: "AIUsageKitTests",
            dependencies: ["AIUsageKit"]),
    ])
