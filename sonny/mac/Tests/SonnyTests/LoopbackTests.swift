import Foundation
import Testing

@testable import Sonny

// Only the disposable server in Tests/loopback.py supplies this configuration.
private let fixture = ProcessInfo.processInfo.environment["SONNY_TEST_LOOPBACK_CONFIG"]

@Test(.enabled(if: fixture != nil))
func nativeSSHLoopback() async throws {
  let config = URL(fileURLWithPath: try #require(fixture))
  let host = Host.ssh("127.0.0.1")
  func call(_ request: Request) async throws -> Reply {
    try await Bridge.call(host, request, sshConfig: config)
  }
  let page = try await call(Request(op: "leads"))
  let leads = try #require(page.agents)
  try #require(leads.map(\.name) == ["atlas.lead"])
  let lead = Session(host: host, store: page.store, agent: leads[0])
  let list = try await call(Request(op: "tasks", target: .init(lead)))
  let tasks = try #require(list.agents)
  try #require(tasks.map(\.name) == ["atlas.check"])
  let child = Session(host: host, store: list.store, agent: tasks[0])
  let sent = try await call(
    Request(op: "send", target: .init(child), text: "synthetic", key: "check"))
  try #require(sent.accepted == true)
  let handle = try #require(sent.handle)
  let wait = try await call(Request(op: "wait", target: .init(child), handle: handle))
  try #require(wait.pending == false)
  #expect(wait.status == "completed")
  let read = try await call(Request(op: "read", target: .init(child)))
  let messages = try #require(read.messages)
  #expect(messages.contains(Line("user", "synthetic")))
  #expect(messages.contains { $0.role == "assistant" && !$0.text.isEmpty })
  let parent = try await call(Request(op: "read", target: .init(lead)))
  #expect(parent.messages == [])
}
