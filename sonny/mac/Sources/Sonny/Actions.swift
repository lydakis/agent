import SwiftUI

struct StartMenu: View {
  @Environment(Desk.self) private var desk
  let lead: Session
  @State private var open = false
  @State private var task = true
  @State private var name = ""
  @State private var brief = ""
  @State private var error: String?
  @State private var busy = false
  var available: Bool { desk.hosts.contains(lead.host) && desk.errors[lead.host] == nil }
  var body: some View {
    if lead.host != .sample && lead.agent.lead {
      Icon("plus.circle", "Start a task or lead") { open = true }.disabled(!available)
        .sheet(isPresented: $open) {
          VStack(alignment: .leading, spacing: 16) {
            Text(lead.agent.name + " · " + lead.host.label).font(.headline)
            Picker("Start", selection: $task) {
              Text("Task").tag(true)
              Text("Lead").tag(false)
            }.pickerStyle(.segmented)
            TextField("Short name", text: $name)
            if task {
              TextField("What should this task do?", text: $brief, axis: .vertical).lineLimit(
                3...10)
            }
            if let error { Text(error).foregroundStyle(.orange).textSelection(.enabled) }
            HStack {
              Spacer()
              Button("Cancel") { open = false }.keyboardShortcut(.cancelAction)
              Button("Start alongside") { start() }.disabled(
                !available || name.isEmpty || (task && brief.isEmpty))
            }
          }.disabled(busy).padding(24).frame(width: 390).interactiveDismissDisabled(busy)
        }
    }
  }
  func start() {
    busy = true
    error = nil
    Task {
      defer { busy = false }
      do {
        let r = try await Bridge.call(
          lead.host,
          Request(
            op: "start", target: .init(lead),
            name: name.trimmingCharacters(in: .whitespacesAndNewlines), brief: task ? brief : nil))
        guard let agent = r.agent else {
          throw Problem(message: "Check Projects before starting again.")
        }
        open = false
        name = ""
        brief = ""
        desk.visit(Session(host: lead.host, store: r.store, agent: agent), beside: true)
      } catch { self.error = error.localizedDescription }
    }
  }
}

struct ToolLine: View {
  let session: Session
  let title: String
  let node: Int64
  @State var open = false
  @State var result = ""
  var body: some View {
    Button {
      open = true
    } label: {
      Label(title, systemImage: "terminal").font(.caption).foregroundStyle(Color.dim)
    }.sheet(isPresented: $open) {
      VStack(alignment: .leading) {
        HStack {
          Text(title).font(.headline)
          Spacer()
          Button("Done") { open = false }.keyboardShortcut(.cancelAction)
        }
        ScrollView {
          Text(result).font(.system(.body, design: .monospaced)).textSelection(.enabled).frame(
            maxWidth: .infinity, alignment: .leading)
        }
      }.padding(20).frame(width: 600, height: 460).task(id: node) {
        result = "Reading…"
        do {
          result =
            try await Bridge.call(
              session.host, Request(op: "tool", target: .init(session), node: node)
            ).tool ?? "No details available."
        } catch { result = error.localizedDescription }
      }
    }
  }
}

struct ApprovalReview: View {
  let conversation: Conversation
  let cards: [Approval]
  @State private var open = false
  @State private var busy = false
  @State private var error: String?
  var body: some View {
    Button("Review approvals (\(cards.count))") { open = true }.foregroundStyle(.yellow).padding(6)
      .sheet(isPresented: $open) {
        VStack(alignment: .leading, spacing: 12) {
          HStack {
            Text(conversation.session.agent.name + " · " + conversation.session.host.label).font(
              .headline)
            Spacer()
            Button("Done") { open = false }.keyboardShortcut(.cancelAction)
          }
          if let error { Text(error).foregroundStyle(.orange) }
          ScrollView {
            ForEach(cards) { card in
              VStack(alignment: .leading, spacing: 10) {
                Text(card.tool).font(.headline)
                if let reason = card.reason { Text(reason) }
                Text(card.arguments).font(.system(.body, design: .monospaced)).textSelection(
                  .enabled)
                if card.incomplete {
                  Text("Arguments incomplete. Approval disabled.").foregroundStyle(.orange)
                }
                HStack {
                  Button("Deny") { decide(card, "deny") }
                  Button("Allow once") { decide(card, "allow") }.disabled(card.incomplete)
                }
                if !card.incomplete, let rule = card.always {
                  Button("Always allow " + rule) { decide(card, "always") }
                }
                Divider()
              }.frame(maxWidth: .infinity, alignment: .leading)
            }
          }
        }.disabled(busy).padding(20).frame(width: 540, height: 430)
      }
  }
  private func decide(_ card: Approval, _ decision: String) {
    let s = conversation.session
    busy = true
    error = nil
    Task {
      defer { busy = false }
      do {
        _ = try await Bridge.call(
          s.host,
          Request(
            op: "decide", target: .init(s), turn: card.turn, call: card.call, token: card.token,
            decision: decision))
        conversation.changed()
        open = false
      } catch { self.error = error.localizedDescription }
    }
  }
}
