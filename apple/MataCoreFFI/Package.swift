// swift-tools-version: 6.0
import PackageDescription

// Swift face of the Rust core. Run `scripts/build-xcframework.sh` first: it builds
// `output/ffi/MataCoreFFI.xcframework` and writes the generated UniFFI bindings into
// `Sources/MataCore/Generated/` (both ignored).
// From the Nix dev shell, run SwiftPM/xcodebuild with a clean environment (the shell exports
// LD, SDKROOT and DEVELOPER_DIR for its own toolchain), e.g.:
//   env -i HOME="$HOME" PATH=/usr/bin:/bin DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer swift test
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
            ]
        ),
        .testTarget(
            name: "MataCoreTests",
            dependencies: ["MataCore"]
        ),
    ]
)
