// swift-tools-version: 6.2
import PackageDescription

let package = Package(
  name: "Sonny",
  platforms: [.macOS(.v15)],
  targets: [
    .executableTarget(name: "Sonny"),
    .testTarget(name: "SonnyTests", dependencies: ["Sonny"]),
  ]
)
