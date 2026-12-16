import Foundation

struct Line: Codable, Equatable {
  let role: String
  let text: String
  init(_ role: String, _ text: String) {
    self.role = role
    self.text = text
  }
}

struct Request: Encodable {
  let op: String
  var target: Target?
  var after: String?
  var from: Int64?
  var text: String?
  var key: String?
  var ask: String?
  var thread: String?
  var offset: Int?
  var store: String?
  var name: String?
  var handle: String?

  struct Target: Encodable {
    var store: String
    var id: Int64
    var name: String
    init(_ session: Session) {
      store = session.store
      id = session.agent.id
      name = session.agent.name
    }
  }
}

struct Reply: Decodable {
  var store: String
  var agents: [Agent]?
  var after: String?
  var from: Int64?
  var messages: [Line]?
  var agent: Agent?
  var accepted: Bool?
  var pins: [String]?
  var pinnedAgents: [Agent]?
  var handle: String?
  var pending: Bool?
  var status: String?
  var details: Details?
  var threads: [Topic]?
  var posts: [Post]?
  var next: Int?
}

struct Problem: LocalizedError {
  let message: String
  var errorDescription: String? { message }
}

enum Bridge {
  static func validAlias(_ name: String) -> Bool {
    name.wholeMatch(of: /[A-Za-z0-9][A-Za-z0-9._-]{0,127}/) != nil
  }

  // A large reply and SSH diagnostics can fill both pipes. Drain them
  // independently without blocking Swift's cooperative executor.
  private static func drain(_ pipe: Pipe) async throws -> Data {
    try await withCheckedThrowingContinuation { continuation in
      DispatchQueue.global().async {
        continuation.resume(with: Result { try pipe.fileHandleForReading.readToEnd() ?? Data() })
      }
    }
  }

  static func call(_ host: Host, _ request: Request, sshConfig: URL? = nil) async throws -> Reply {
    try Task.checkCancellation()
    return try await Task.detached(priority: .userInitiated) {
      let p = Process()
      switch host {
      case .ssh(let alias):
        guard validAlias(alias) else { throw Problem(message: "Enter an SSH config host alias.") }
        p.executableURL = URL(filePath: "/usr/bin/ssh")
        let config = sshConfig.map { ["-F", $0.path] } ?? []
        p.arguments =
          config + [
            "-T", "-oBatchMode=yes", "-oConnectTimeout=8", "-oStrictHostKeyChecking=yes",
            "-oUpdateHostKeys=no", "-oForwardAgent=no", "-oClearAllForwardings=yes",
            "--", alias, "sonny app",
          ]
      case .local:
        p.executableURL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/sonny")
        p.arguments = ["app"]
      case .sample:
        throw Problem(message: "Demo works offline.")
      }
      let bytes = try JSONEncoder().encode(request)
      guard bytes.count <= 1_048_576 else { throw Problem(message: "Message exceeds 1 MiB.") }
      let input = Pipe()
      let output = Pipe()
      p.standardInput = input
      p.standardOutput = output
      let diagnostics = Pipe()
      p.standardError = diagnostics
      try p.run()
      DispatchQueue.global().asyncAfter(deadline: .now() + 30) { [weak p] in
        if let p, p.isRunning { p.terminate() }
      }
      DispatchQueue.global().async {
        let writer = input.fileHandleForWriting
        let enabled: Int32 = 1
        _ = fcntl(writer.fileDescriptor, F_SETNOSIGPIPE, enabled)
        try? writer.write(contentsOf: bytes)
        try? writer.close()
      }
      async let errors = drain(diagnostics)
      let data = try await drain(output)
      let stderr = try await errors
      p.waitUntilExit()
      guard p.terminationStatus == 0 else {
        let detail = String(decoding: stderr.prefix(512), as: UTF8.self)
        throw Problem(message: detail.isEmpty ? "Host disconnected or timed out." : detail)
      }
      guard let line = data.split(separator: 10).last else {
        throw Problem(message: "No host response.")
      }
      let reply = try JSONDecoder().decode(Reply.self, from: line)
      if let target = request.target, target.store != reply.store {
        throw Problem(message: "Host store changed.")
      }
      return reply
    }.value
  }
}
