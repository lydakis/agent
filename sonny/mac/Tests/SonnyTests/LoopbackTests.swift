import Foundation
import Testing

@testable import Sonny

// Only the disposable server in Tests/loopback.py supplies this configuration.
private let fixture = ProcessInfo.processInfo.environment["SONNY_TEST_LOOPBACK_CONFIG"]

@Test(.enabled(if: fixture != nil))
@MainActor func nativeSSHLoopback() async throws {
  let config = URL(fileURLWithPath: try #require(fixture))
  let host = Host.ssh("127.0.0.1")
  var changed = Set<String>()
  Bridge.sshConfig = config
  Bridge.addresses = [Address(name: "fixture", host: "127.0.0.1", command: "/fixture/bin/sonny")]
  Bridge.changed = { _, frame in changed.formUnion(frame.bots ?? []) }
  defer {
    Bridge.disconnected = nil
    Bridge.sshConfig = nil
    Bridge.changed = nil
    Bridge.addresses = []
    Bridge.close(host)
  }
  @MainActor func call(_ request: Request) async throws -> Reply {
    try await Bridge.call(host, request)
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
  for _ in 0..<100 {
    if changed.contains("other.lead") && changed.contains("atlas.check") { break }
    try await Task.sleep(for: .milliseconds(30))
  }
  #expect(changed.contains("other.lead"))
  #expect(changed.contains("atlas.check"))

  // The fixture drops the session when it gets this request. Exercise
  // the same reconnect path as Desk.prepare without reading local settings.
  let desk = Desk(defaults: try #require(UserDefaults(suiteName: UUID().uuidString)))
  desk.hosts = [host]
  Bridge.disconnected = { host, error in desk.lost(host, error) }
  do {
    _ = try await call(Request(op: "commons"))
    Issue.record("Expected a dropped connection")
  } catch {
    #expect(desk.errors[host] != nil)
  }
  for _ in 0..<150 {
    if desk.leads[host]?.count == 2 { break }
    try await Task.sleep(for: .milliseconds(40))
  }
  #expect(desk.errors[host] == nil)
  #expect(Set(desk.leads[host]?.map(\.agent.name) ?? []) == ["atlas.lead", "other.lead"])
  desk.disconnect(host)
}
