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
  var live: Bool?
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
struct Approval: Decodable, Identifiable {
  let turn: Int64
  let token: Int64
  let call, tool, arguments: String
  let incomplete: Bool
  let reason, always: String?
  var id: String { "\(turn)/\(call)/\(token)" }
}
struct Details: Decodable {
  var questions: [Question]
  let approvals: [Approval]
  var notes: [Widget]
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
    ], approvals: [],
    notes: [
      Widget(
        title: "Field test",
        body: "Saturday · North trailhead\n\n✓  Map tiles\n✓  Route preview\n○  Offline cache",
        kind: "pinned"),
      Widget(title: "Storage budget", body: "32 MB of 50 MB", kind: "pinned"),
    ], ready: true, paused: false, used: 19000, window: 100000)
}

extension Desk {
  var liveMargin: Session? {
    guard let s = marginSession, hosts.contains(s.host), s.host != .sample,
      conversations[s]?.details?.notes.contains(where: { $0.live == true }) == true
    else { return nil }
    return s
  }
  func watchMargin(_ host: Host, _ session: Session?) {
    guard hosts.contains(host), Bridge.channels[host] != nil else { return }
    Task {
      guard liveMargin == session || (session == nil && liveMargin?.host != host) else { return }
      _ = try? await Bridge.call(
        host, Request(op: "watch", target: session.map(Request.Target.init)))
    }
  }
  func saveHosts() {
    if !demo { defaults.set(try? JSONEncoder().encode(hosts), forKey: "liveHosts") }
  }
  func connect(_ host: Host) {
    guard !demo, host != .sample else { return }
    if !hosts.contains(host) {
      hosts.append(host)
      saveHosts()
    }
    retry.removeValue(forKey: host)?.cancel()
    reload(host)
  }
  func disconnect(_ host: Host) {
    hosts.removeAll { $0 == host }
    saveHosts()
    retry.removeValue(forKey: host)?.cancel()
    leads[host] = nil
    pins[host] = nil
    errors[host] = nil
    Bridge.close(host)
  }
  func lost(_ host: Host, _ reason: String) {
    guard hosts.contains(host), retry[host] == nil else { return }
    errors[host] = reason + " · Reconnecting…"
    let delay = delays[host] ?? 1
    delays[host] = min(30, delay * 2)
    retry[host] = Task {
      do { try await Task.sleep(for: .seconds(delay)) } catch { return }
      retry[host] = nil
      reload(host)
    }
  }
  func receive(_ host: Host, _ frame: Update) {
    guard hosts.contains(host) else { return }
    if let s = liveMargin, s.host == host, s.store == frame.store, s.agent.name == frame.name,
      s.agent.id == frame.agentID, let notes = frame.notes
    {
      conversations[s]?.details?.notes = notes
    }
    if frame.commons == true { commonsRevision[host, default: 0] += 1 }
    if frame.pins == true { reload(host) }
    guard frame.event == "changed" else { return }
    let names = Set(frame.bots ?? [])
    let all = frame.all == true
    reload(host)
    for (key, c) in conversations where key.host == host && (all || names.contains(key.agent.name))
    { c.changed() }
    for s in watching.keys
    where s.host == host && (all || names.contains(where: { $0.hasPrefix(s.agent.project + ".") }))
    { loadTasks(s) }
  }
  func reload(_ host: Host) {
    guard hosts.contains(host), host != .sample else { return }
    guard loading.insert(host).inserted else {
      pendingHosts.insert(host)
      return
    }
    Task {
      defer {
        loading.remove(host)
        if pendingHosts.remove(host) != nil && retry[host] == nil { reload(host) }
      }
      do {
        let result = try await Bridge.call(host, Request(op: "leads"))
        guard hosts.contains(host) else { return }
        let resuming = errors[host] != nil || leads[host] == nil
        errors[host] = nil
        delays[host] = nil
        leads[host] = (result.agents ?? []).map {
          Session(host: host, store: result.store, agent: $0)
        }
        if !editingPins.contains(host) { updatePins(host, result) }
        if resuming {
          if let s = liveMargin, s.host == host { watchMargin(host, s) }
          commonsRevision[host, default: 0] += 1
          for (s, c) in conversations where s.host == host { c.changed() }
          for s in watching.keys where s.host == host { loadTasks(s) }
        }
      } catch { lost(host, error.localizedDescription) }
    }
  }
  func watch(_ lead: Session) {
    watching[lead, default: 0] += 1
    if watching[lead] == 1 { loadTasks(lead) }
  }
  func unwatch(_ lead: Session) {
    if (watching[lead] ?? 0) <= 1 { watching[lead] = nil } else { watching[lead, default: 1] -= 1 }
  }
  func loadTasks(_ session: Session, more: Bool = false) {
    guard hosts.contains(session.host), session.agent.lead else { return }
    if session.host == .sample {
      tasks[session] = Demo.children(session)
      return
    }
    guard fetching.insert(session).inserted else {
      pendingTasks.insert(session)
      return
    }
    taskErrors[session] = nil
    Task {
      defer {
        fetching.remove(session)
        if pendingTasks.remove(session) != nil && watching[session] != nil { loadTasks(session) }
      }
      do {
        var after = more ? cursor[session] : nil
        var batch = more ? tasks[session] ?? [] : []
        let count = tasks[session]?.count ?? 0
        repeat {
          guard hosts.contains(session.host) else { return }
          let r = try await Bridge.call(
            session.host, Request(op: "tasks", target: .init(session), after: after))
          batch += (r.agents ?? []).map { Session(host: session.host, store: r.store, agent: $0) }
          after = r.after
        } while after != nil && batch.count < count
        tasks[session] = batch
        cursor[session] = after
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
