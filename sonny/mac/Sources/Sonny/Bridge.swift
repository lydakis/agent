import Foundation

struct Line: Codable, Equatable {
  let role: String
  let text: String
  var node: Int64?
  init(_ role: String, _ text: String) {
    self.role = role
    self.text = text
  }
}

struct Request: Encodable {
  let op: String
  var target: Target?
  var after: String?
  var since: Int64?
  var from: Int64?
  var text: String?
  var key: String?
  var ask: String?
  var thread: String?
  var offset: Int?
  var store: String?
  var name: String?
  var brief: String?
  var turn: Int64?
  var call: String?
  var token: Int64?
  var decision: String?
  var title: String?
  var node: Int64?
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
  var head: Int64?
  var delta: Bool?
  var tool: String?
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

struct Address: Decodable, Identifiable {
  var name: String
  var host: String
  var command: String?
  var id: String { name }
}

struct Update: Decodable {
  var name: String?
  var agentID: Int64?
  var notes: [Widget]?
  var event: String?
  var bots: [String]?
  var all: Bool?
  var pins: Bool?
  var commons: Bool?
  var store: String?
  var id: Int?
  var reply: Reply?
  var error: String?
  var `protocol`: Int?
}

@MainActor enum Bridge {
  static var addresses: [Address] = []
  static var channels: [Host: Channel] = [:]
  static var changed: ((Host, Update) -> Void)?
  static var disconnected: ((Host, String) -> Void)?
  static var helper: URL { Bundle.main.bundleURL.appending(path: "Contents/Helpers/sonny") }

  nonisolated static func validAlias(_ name: String) -> Bool {
    name.wholeMatch(of: /[A-Za-z0-9][A-Za-z0-9._-]{0,127}(@[A-Za-z0-9][A-Za-z0-9._-]{0,127})?/)
      != nil
  }

  // The host client reads its own TOML and returns only the SSH destinations.
  static func destinations() async throws -> [Address] {
    struct List: Decodable { let hosts: [Address] }
    let url = helper
    return try await Task.detached {
      let p = Process()
      let output = Pipe()
      p.executableURL = url
      p.arguments = ["app", "hosts"]
      p.standardOutput = output
      p.standardError = FileHandle.nullDevice
      try p.run()
      let data = try output.fileHandleForReading.readToEnd() ?? Data()
      p.waitUntilExit()
      guard p.terminationStatus == 0 else {
        throw Problem(message: "Could not read Sonny host settings.")
      }
      return try JSONDecoder().decode(List.self, from: data).hosts
    }.value
  }

  static func process(_ host: Host, config: URL?) throws -> Process {
    let p = Process()
    switch host {
    case .local:
      p.executableURL = helper
      if let path = Bundle.main.url(forResource: "AgentPath", withExtension: nil),
        let bin = try? String(contentsOf: path, encoding: .utf8), bin.hasPrefix("/")
      {
        var env = ProcessInfo.processInfo.environment
        env["AGENT_BIN"] = bin
        p.environment = env
      }
      p.arguments = ["app"]
    case .sample: throw Problem(message: "Demo works offline.")
    case .ssh(let alias):
      guard validAlias(alias) else { throw Problem(message: "Invalid SSH destination.") }
      let command: String
      if let path = addresses.first(where: { $0.host == alias })?.command {
        command = "exec '" + path.replacingOccurrences(of: "'", with: "'\\''") + "' app"
      } else {
        command =
          #"export PATH="$PATH:$HOME/.local/bin:/home/linuxbrew/.linuxbrew/bin:/opt/homebrew/bin:/usr/local/bin"; exec sonny app"#
      }
      p.executableURL = URL(filePath: "/usr/bin/ssh")
      p.arguments =
        (config.map { ["-F", $0.path] } ?? []) + [
          "-T", "-oBatchMode=yes", "-oConnectTimeout=20", "-oServerAliveInterval=15",
          "-oServerAliveCountMax=3", "-oControlMaster=no", "-oControlPath=none",
          "-oStrictHostKeyChecking=yes", "-oUpdateHostKeys=no", "-oForwardAgent=no",
          "-oClearAllForwardings=yes", "--", alias, command,
        ]
    }
    return p
  }

  static var sshConfig: URL?
  static func call(_ host: Host, _ request: Request) async throws -> Reply {
    try Task.checkCancellation()
    if channels[host] == nil {
      let connection = try Channel(host, process: process(host, config: sshConfig))
      channels[host] = connection
    }
    guard let channel = channels[host] else { throw Problem(message: "Disconnected") }
    let result = try await channel.send(request)
    if let expected = request.target?.store ?? request.store, result.store != expected {
      throw Problem(message: "The store changed. Choose the agent again in Projects.")
    }
    return result
  }
  static func close(_ host: Host) {
    channels.removeValue(forKey: host)?.end("Disconnected")
  }
}

// Only a successful handshake releases queued requests. Never resend an
// unacknowledged write. Reconnection starts with fresh reads.
@MainActor final class Channel {
  struct Frame: Encodable {
    let id: Int
    let request: Request
  }
  let host: Host
  private let process: Process
  private let writer: FileHandle
  private let queue = DispatchQueue(label: "Sonny.send")
  private var pending: [Int: CheckedContinuation<Reply, Error>] = [:]
  private var queued: [Data] = []
  private var serial = 0
  private var ready = false
  private var closed = false
  private var diagnostic = ""

  init(_ host: Host, process: Process) throws {
    self.host = host
    self.process = process
    let input = Pipe()
    let output = Pipe()
    let errors = Pipe()
    writer = input.fileHandleForWriting
    _ = fcntl(writer.fileDescriptor, F_SETNOSIGPIPE, 1)
    process.standardInput = input
    process.standardOutput = output
    process.standardError = errors
    try process.run()
    DispatchQueue.global().async { [weak self] in
      var saved = Data()
      while true {
        let chunk = errors.fileHandleForReading.availableData
        if chunk.isEmpty { break }
        saved.append(chunk)
        saved = Data(saved.suffix(768))
        let text = String(decoding: saved, as: UTF8.self)
        DispatchQueue.main.async { [weak self] in self?.diagnostic = text }
      }
    }
    DispatchQueue.global().async { [weak self] in
      var buffer = Data()
      do {
        while true {
          let block = output.fileHandleForReading.availableData
          if block.isEmpty { break }
          buffer.append(block)
          while let newline = buffer.firstIndex(of: 10) {
            let frame = try JSONDecoder().decode(Update.self, from: buffer[..<newline])
            buffer.removeSubrange(...newline)
            DispatchQueue.main.async { [weak self] in self?.receive(frame) }
          }
        }
        DispatchQueue.main.async { [weak self] in
          self?.end("Host disconnected. Check the Sonny version and path.")
        }
      } catch {
        DispatchQueue.main.async { [weak self] in
          self?.end("Invalid host reply. Install matching Sonny versions.")
        }
      }
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 30) { [weak self] in
      if let self, !self.ready { self.end("Timed out waiting for Sonny.") }
    }
  }

  func send(_ request: Request) async throws -> Reply {
    guard !closed, pending.count < 128 else {
      throw Problem(message: "Connection unavailable or busy.")
    }
    serial += 1
    let id = serial
    var data = try JSONEncoder().encode(Frame(id: id, request: request))
    data.append(10)
    guard data.count <= 1_048_576 else { throw Problem(message: "Request exceeds 1 MiB.") }
    return try await withCheckedThrowingContinuation { continuation in
      pending[id] = continuation
      if ready { write(data) } else { queued.append(data) }
    }
  }
  private func write(_ data: Data) {
    queue.async { [weak self, writer] in
      do { try writer.write(contentsOf: data) } catch {
        DispatchQueue.main.async { [weak self] in self?.end("Could not reach the host.") }
      }
    }
  }
  private func receive(_ frame: Update) {
    guard !closed else { return }
    if frame.event == "ready" {
      guard frame.protocol == 1, !ready else {
        end("Unsupported Sonny protocol.")
        return
      }
      ready = true
      queued.forEach(write)
      queued.removeAll()
    } else if let id = frame.id, let waiting = pending.removeValue(forKey: id) {
      if let reply = frame.reply {
        waiting.resume(returning: reply)
      } else {
        waiting.resume(throwing: Problem(message: frame.error ?? "Invalid response."))
      }
    } else if frame.event != nil {
      Bridge.changed?(host, frame)
    }
  }
  func end(_ reason: String) {
    guard !closed else { return }
    closed = true
    let message = diagnostic.isEmpty ? reason : diagnostic
    if process.isRunning { process.terminate() }
    queue.async { [writer] in try? writer.close() }
    for continuation in pending.values { continuation.resume(throwing: Problem(message: message)) }
    pending.removeAll()
    if Bridge.channels[host] === self {
      Bridge.channels[host] = nil
      Bridge.disconnected?(host, message)
    }
  }
}
