import Foundation

struct Topic: Decodable {
  let thread: String
  let title: String
  let posts: Int
}
struct Post: Decodable {
  let by: String
  var text: String?
  var `do`: String?
}
struct Widget: Decodable {
  let title: String
  let body: String
  let kind: String
  var opens: String?
}
struct Question: Decodable, Identifiable {
  struct Option: Decodable {
    let label: String
    let explanation: String
    let recommended: Bool
  }
  let id: String
  let title: String
  let body: String
  let options: [Option]
}
struct Details: Decodable {
  var questions: [Question]
  let approvals: Int
  let notes: [Widget]
  let ready: Bool
  let paused: Bool
  var used: Int?
  var window: Int?
  var instructions: Int?
  var tools: Int?
  var left: String? {
    guard let used, let window, window > 0 else { return nil }
    return "\(max(0,100 - Int(Double(used) * 100 / Double(window))))% left"
  }
  static let sample = Details(
    questions: [
      Question(
        id: "route", title: "Include the lake detour?",
        body: "Adding the trail to the overlook costs another 4 MB.",
        options: [
          .init(
            label: "Include it", explanation: "Keep the whole loop available.", recommended: true),
          .init(label: "Skip it", explanation: "Keep the download at 32 MB.", recommended: false),
        ])
    ], approvals: 0,
    notes: [
      Widget(
        title: "Field test",
        body: "Saturday · North trailhead\n\n✓  Map tiles\n✓  Route preview\n○  Offline cache",
        kind: "pinned"),
      Widget(title: "Storage budget", body: "32 MB of 50 MB", kind: "pinned"),
    ], ready: true, paused: false, used: 19000, window: 100000)
}

extension Desk {
  func connect(_ host: Host) {
    if !hosts.contains(host) { hosts.append(host) }
    reload(host)
  }
  func reload(_ host: Host) {
    guard host != .sample, !loading.contains(host) else { return }
    loading.insert(host)
    errors[host] = nil
    Task {
      defer { loading.remove(host) }
      do {
        let result = try await Bridge.call(host, Request(op: "leads"))
        leads[host] = (result.agents ?? []).map {
          Session(host: host, store: result.store, agent: $0)
        }
        if !editingPins.contains(host) { updatePins(host, result) }
      } catch { errors[host] = error.localizedDescription }
    }
  }
  func loadTasks(_ session: Session, more: Bool = false) {
    guard hosts.contains(session.host), session.agent.lead, !fetching.contains(session) else {
      return
    }
    if session.host == .sample {
      tasks[session] = Demo.children(session)
      return
    }
    fetching.insert(session)
    taskErrors[session] = nil
    Task {
      defer { fetching.remove(session) }
      do {
        let r = try await Bridge.call(
          session.host,
          Request(op: "tasks", target: .init(session), after: more ? cursor[session] : nil))
        let batch = (r.agents ?? []).map { Session(host: session.host, store: r.store, agent: $0) }
        tasks[session] = (more ? tasks[session] ?? [] : []) + batch
        cursor[session] = r.after
      } catch { taskErrors[session] = error.localizedDescription }
    }
  }
  func parent(_ session: Session) -> Session? {
    leads[session.host]?.first {
      $0.store == session.store && $0.agent.id == session.agent.parent
        && $0.agent.name == session.agent.owner
    }
  }
  func visit(_ s: Session, beside: Bool = false) {
    if beside {
      show(.chat(s))
    } else {
      layout.visit(.chat(s))
      save()
    }
  }
  func projects() {
    layout.visit(.projects)
    save()
  }
}
