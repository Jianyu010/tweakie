// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "Tweakie",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "Tweakie", targets: ["Tweakie"]),
    ],
    targets: [
        // Context capture + agent providers. No UI; unit-testable.
        .target(
            name: "TweakieCore",
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
        // Menu-bar app: hotkey, ask panel, settings.
        .executableTarget(
            name: "Tweakie",
            dependencies: ["TweakieCore"],
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
        .testTarget(
            name: "TweakieCoreTests",
            dependencies: ["TweakieCore"],
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
    ]
)
