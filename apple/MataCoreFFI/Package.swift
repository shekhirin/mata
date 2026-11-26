// swift-tools-version: 6.0
import PackageDescription

// Swift face of the Rust core. Run `scripts/build-xcframework.sh` first: it builds
// `output/ffi/MataCoreFFI.xcframework` and writes the generated UniFFI bindings into
// `Sources/MataCore/Generated/` (both ignored).
// In the Nix dev shell, `swift` and `xcodebuild` already run the host Xcode in a clean
// environment (see flake.nix), e.g. `swift test`.
let package = Package(
    name: "MataCoreFFI",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "MataCore", targets: ["MataCore"]),
    ],
    targets: [
        .binaryTarget(
            name: "MataCoreFFI",
            path: "../../output/ffi/MataCoreFFI.xcframework"
        ),
        .target(
            name: "MataCore",
            dependencies: ["MataCoreFFI"],
            linkerSettings: [
                // Rust's std for Apple targets links libiconv.
                .linkedLibrary("iconv"),
                // mata-metal's Objective-C bridge (RWKV on the GPU); a static library does
                // not carry its framework dependencies.
                .linkedFramework("Metal"),
                .linkedFramework("Foundation"),
            ]
        ),
        .testTarget(
            name: "MataCoreTests",
            dependencies: ["MataCore"]
        ),
    ]
)
