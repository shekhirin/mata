// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "MataUI",
    platforms: [.macOS(.v14), .iOS(.v17)],
    products: [
        .library(name: "MataUI", targets: ["MataUI"]),
    ],
    targets: [
        .target(
            name: "MataUI",
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
        .testTarget(
            name: "MataUITests",
            dependencies: ["MataUI"],
            swiftSettings: [.swiftLanguageMode(.v6)]
        ),
    ]
)
