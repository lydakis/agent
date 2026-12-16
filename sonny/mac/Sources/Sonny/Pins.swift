import SwiftUI

struct Pin: Identifiable {
  var id: String { name }
  let host: Host
  let store: String
  let name: String
  let session: Session?
  init(_ session: Session) {
    self.init(host: session.host, store: session.store, name: session.agent.name, session: session)
  }
  init(host: Host, store: String, name: String, session: Session?) {
    self.host = host
    self.store = store
    self.name = name
    self.session = session
  }
}

extension Desk {
  func isPinned(_ s: Session) -> Bool {
    pins[s.host]?.contains { $0.name == s.agent.name && $0.store == s.store } == true
  }
  func togglePin(_ s: Session) { changePin(Pin(s), remove: isPinned(s)) }
  func updatePins(_ host: Host, _ result: Reply) {
    pins[host] = (result.pins ?? []).map { name in
      let lead = leads[host]?.first { $0.store == result.store && $0.agent.name == name }
      let row = result.pinnedAgents?.first { $0.name == name }
      let found = row.map { Session(host: host, store: result.store, agent: $0) }
      return Pin(host: host, store: result.store, name: name, session: lead == found ? lead : found)
    }
  }
  func changePin(_ pin: Pin, remove: Bool) {
    let host = pin.host
    guard hosts.contains(host), !editingPins.contains(host) else { return }
    if host == .sample {
      if remove {
        pins[host]?.removeAll { $0.name == pin.name }
      } else if (pins[host]?.count ?? 0) >= 9 {
        pinError = "Unpin an agent first. You can pin up to nine."
      } else {
        pins[host, default: []].append(pin)
      }
      return
    }
    let request: Request
    if remove {
      request = Request(op: "unpin", store: pin.store, name: pin.name)
    } else if let s = pin.session {
      request = Request(op: "pin", target: .init(s))
    } else {
      return
    }
    editingPins.insert(host)
    Task {
      defer { editingPins.remove(host) }
      do { updatePins(host, try await Bridge.call(host, request)) } catch {
        pinError = error.localizedDescription
      }
    }
  }
}

struct PinAction: View {
  @Environment(Desk.self) var desk
  let s: Session
  var body: some View {
    Button(desk.isPinned(s) ? "Unpin Agent" : "Pin Agent") { desk.togglePin(s) }
      .disabled(!desk.hosts.contains(s.host) || desk.editingPins.contains(s.host))
  }
}
