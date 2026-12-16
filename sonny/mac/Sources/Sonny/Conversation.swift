import SwiftUI

extension Desk {
  func conversation(_ s: Session) -> Conversation {
    if let current = conversations[s] { return current }
    let c = Conversation(s)
    conversations[s] = c
    return c
  }
}

@MainActor @Observable final class Conversation {
  let session: Session
  var messages: [Line] = []
  var details: Details?
  var agent: Agent

  var answering: String?
  var loading = false
  var error: String?
  var head: Int64?
  var older: Int64?
  var loaded = false
  var revision = 0
  var sending = false
  var draft = ""
  var answerDraft = ""
  var lastSend: String?
  private var waitingFor: String?
  private var observing = false
  private var visible = 0
  private var dirty = false
  func changed() {
    guard visible > 0 else {
      loaded = false
      return
    }
    guard !loading else {
      dirty = true
      return
    }
    Task { await load() }
  }
  func appear() {
    visible += 1
    observeTurn()
  }
  func disappear() { visible = max(0, visible - 1) }
  private func observeTurn() {
    guard !observing, waitingFor != nil, visible > 0 else { return }
    observing = true
    Task {
      defer { observing = false }
      while visible > 0, let handle = waitingFor {
        do {
          let reply = try await Bridge.call(
            session.host, Request(op: "wait", target: .init(session), handle: handle))
          guard waitingFor == handle else { continue }
          if reply.pending != true {
            waitingFor = nil
            if let status = reply.status { lastSend = "Turn " + status }
          }
          if visible > 0 && !loading { await load() }
        } catch {
          if waitingFor == handle {
            waitingFor = nil
            lastSend = nil
            self.error = "Lost the turn receipt. Check delivery before sending again."
          }
        }
      }
    }
  }
  init(_ session: Session) {
    self.session = session
    agent = session.agent
    if session.host == .sample {
      messages = Demo.history(session)
      if session.agent.id == 0 { details = .sample }
      loaded = true
    }
  }
  func load(earlier: Bool = false) async {
    guard session.host != .sample, !loading else { return }
    loading = true
    defer {
      loading = false
      if dirty {
        dirty = false
        changed()
      }
    }
    error = nil
    do {
      let r = try await Bridge.call(
        session.host,
        Request(
          op: "read", target: .init(session), since: earlier ? nil : head,
          from: earlier ? older : nil))
      if earlier {
        messages.insert(contentsOf: r.messages ?? [], at: 0)
      } else if r.delta == true {
        if let lines = r.messages, !lines.isEmpty {
          messages += lines
          revision += 1
        }
      } else {
        let fresh = r.messages ?? []
        if fresh != messages {
          messages = fresh
          revision += 1
        }
      }
      agent = r.agent ?? agent
      if !earlier { head = r.head }
      if r.delta != true { older = r.from }
      loaded = true
      if !earlier {
        let snapshot = try await Bridge.call(
          session.host, Request(op: "details", target: .init(session)))
        details = snapshot.details
        if let answering, !(details?.questions.contains { $0.id == answering } ?? false) {
          self.answering = nil
        }
      }
    } catch { self.error = error.localizedDescription }
  }
  func submit(_ text: String, answer: String? = nil) {
    guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, !sending else { return }
    if session.host == .sample {
      messages.append(Line("user", text))
      if let answer { details?.questions.removeAll { $0.id == answer } }
      clear(answer)
      revision += 1
      return
    }
    guard loaded else { return }
    sending = true
    Task {
      defer { sending = false }
      do {
        let request = Request(
          op: answer == nil ? "send" : "answer", target: .init(session), text: text,
          key: answer == nil ? UUID().uuidString : nil, ask: answer)
        let r = try await Bridge.call(session.host, request)
        guard r.accepted == true else { throw Problem(message: "Missing confirmation.") }
        clear(answer)
        lastSend = "Message accepted"
        await load()
        waitingFor = r.handle
        observeTurn()
      } catch {
        self.error = "\(error.localizedDescription)\nCheck delivery before sending again."
      }
    }
  }
  private func clear(_ answer: String?) {
    if answer == nil {
      draft = ""
    } else {
      answerDraft = ""
      answering = nil
    }
  }
}
