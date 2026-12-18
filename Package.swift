// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "RasterTerminal",
    platforms: [.macOS(.v11)],
    products: [.library(name: "RasterTerminal", type: .static, targets: ["RasterTerminal"])],
    dependencies: [
        .package(url: "https://github.com/migueldeicaza/SwiftTerm.git", exact: "1.99.6")
    ],
    targets: [
        .target(name: "RasterTerminal", dependencies: ["SwiftTerm"], path: "src/terminal")
    ]
)
