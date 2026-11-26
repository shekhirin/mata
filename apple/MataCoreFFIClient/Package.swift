// swift-tools-version: 6.0
import PackageDescription

// Implements MataUI's `MataCoreClient` on top of the Rust core (MataCoreFFI), so MataUI
// itself stays FFI-free and testable with its fake client. Build the xcframework first
// (`scripts/build-xcframework.sh`).
let package = Package(
    name: "MataCoreFFIClient",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "MataCoreFFIClient", targets: ["MataCoreFFIClient"]),
    ],
    dependencies: [
        .package(path: "../MataUI"),
        .package(path: "../MataCoreFFI"),
    ],
    targets: [
        .target(
            name: "MataCoreFFIClient",
            dependencies: [
                .product(name: "MataUI", package: "MataUI"),
                .product(name: "MataCore", package: "MataCoreFFI"),
            ],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
        .testTarget(
            name: "MataCoreFFIClientTests",
            dependencies: ["MataCoreFFIClient"],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
    ]
)
