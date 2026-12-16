import SwiftUI

struct Chat: View {
  @Environment(Desk.self) var desk
  @Bindable var c: Conversation
  let id: UUID
  var focus: FocusState<UUID?>.Binding
  @State var context = false
  @State var choices = false
  var s: Session { c.session }
  var body: some View {
    VStack(spacing: 0) {
      transcript
      if let error = c.error {
        Text(error).foregroundStyle(.orange).lineLimit(5).textSelection(.enabled).padding(8)
      }
      if c.details?.paused == true { Text("Agents paused on host").foregroundStyle(.orange) }
      if let error = desk.errors[s.host] { Text(error).foregroundStyle(.orange).lineLimit(3) }
      if let cards = c.details?.approvals, !cards.isEmpty, desk.hosts.contains(s.host) {
        ApprovalReview(conversation: c, cards: cards)
      }
      if let q = c.details?.questions.first(where: { $0.id == c.answering }) {
        ask(q).frame(maxHeight: 260)
      }
      composer
      footer
    }.frame(maxWidth: .infinity, maxHeight: .infinity)
      .background(Color(hex: 0x202b33))
      .id(s).task(id: desk.hosts.contains(s.host)) {
        if desk.hosts.contains(s.host) && (!c.loaded || s.host != .sample) { await c.load() }
      }
      .onAppear { c.appear() }.onDisappear { c.disappear() }
      .onExitCommand { if c.answering != nil { c.answering = nil } else { desk.margin = false } }
  }
  var transcript: some View {
    ScrollViewReader { proxy in
      ScrollView {
        LazyVStack(alignment: .leading, spacing: 18) {
          if !desk.hosts.contains(s.host) {
            Button("Connect to " + s.host.label) { desk.connect(s.host) }
          }
          if c.older != nil {
            Button("Load earlier messages") { Task { await c.load(earlier: true) } }
          }
          ForEach(Array(c.messages.enumerated()), id: \.offset) { _, line in
            message(line)
          }
          if c.agent.running || c.loading {
            HStack {
              ProgressView().controlSize(.small)
              Text(c.loading ? "Reading…" : "Working…")
            }.foregroundStyle(.secondary)
          } else if let last = c.lastSend {
            Text(last).foregroundStyle(.secondary)
          }
          Color.clear.frame(height: 1).id("end")
        }.padding(.horizontal, 20).padding(.top, 22).frame(maxWidth: 770)
      }.defaultScrollAnchor(.bottom, for: .initialOffset)
        .onChange(of: c.revision) { proxy.scrollTo("end", anchor: .bottom) }
    }
  }
  @ViewBuilder func message(_ line: Line) -> some View {
    switch line.role {
    case "tool" where line.node != nil && desk.hosts.contains(s.host):
      if let node = line.node { ToolLine(session: s, title: line.text, node: node).id(node) }
    case "tool", "notice":
      Label(line.text, systemImage: line.role == "tool" ? "terminal" : "info.circle")
        .font(.system(size: 12)).foregroundStyle(Color.dim)
    case "user":
      HStack {
        Spacer(minLength: 16)
        Text(line.text).lineSpacing(3).textSelection(.enabled)
          .padding(.horizontal, 14).padding(.vertical, 11).background(
            Color(hex: 0x374a55), in: .rect(cornerRadius: 15))
      }
    default:
      Text(
        (try? AttributedString(
          markdown: line.text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
          ?? AttributedString(line.text)
      )
      .font(.system(size: 14)).lineSpacing(4).textSelection(.enabled).fixedSize(
        horizontal: false, vertical: true)
    }
  }
  var composer: some View {
    VStack(spacing: 10) {
      HStack(alignment: .center) {
        TextField(
          c.answering == nil ? "Message \(s.agent.display)…" : "Your answer…",
          text: c.answering == nil ? $c.draft : $c.answerDraft, axis: .vertical
        )
        .textFieldStyle(.plain).font(.system(size: 14)).lineLimit(1...6).focused(focus, equals: id)
        .onKeyPress(.return, phases: .down) { press in
          guard press.modifiers.isEmpty else { return .ignored }
          send()
          return .handled
        }.disabled(c.sending)
        Button {
          send()
        } label: {
          Image(systemName: "arrow.up").font(.system(size: 15, weight: .semibold)).frame(
            width: 28, height: 28)
        }
        .buttonStyle(Hover(radius: 15, fill: input.isEmpty ? .white.opacity(0.08) : .sea))
        .disabled(
          input.isEmpty || c.sending || !c.loaded || !desk.hosts.contains(s.host)
            || desk.errors[s.host] != nil
        ).help("Send or steer  ↩")
      }
    }.padding(13).background(Color(hex: 0x2c3942), in: .rect(cornerRadius: 17))
      .overlay(
        RoundedRectangle(cornerRadius: 17).strokeBorder(.white.opacity(0.12), lineWidth: 0.7)
      )
      .padding(.horizontal, 13).padding(.top, 8).frame(maxWidth: 800)
  }
  var input: String { c.answering == nil ? c.draft : c.answerDraft }
  func send() {
    guard desk.hosts.contains(s.host), desk.errors[s.host] == nil else { return }
    if c.answering == nil && input.hasPrefix("/") {
      switch input.trimmingCharacters(in: .whitespacesAndNewlines) {
      case "/status", "/tasks": if s.agent.lead { desk.show(.tasks(s)) } else { desk.margin = true }
      case "/sky": desk.show(.sky)
      case "/commons": desk.show(.commons)
      case "/projects", "/switch": desk.show(.projects)
      case "/context": context = true
      case "/margin": desk.margin.toggle()
      case "/pin": desk.togglePin(s)
      default:
        c.error = "Unsupported command. Try /status, /switch, /margin, /context, /sky or /commons."
        return
      }
      c.draft = ""
    } else {
      c.submit(input, answer: c.answering)
    }
  }
  var footer: some View {
    HStack(spacing: 8) {
      Button {
        context.toggle()
      } label: {
        Text(
          [s.host.label, c.agent.model ?? "", c.agent.role].filter { !$0.isEmpty }.joined(
            separator: " · ")
        ).lineLimit(1)
      }.popover(isPresented: $context) {
        VStack(alignment: .leading, spacing: 9) {
          Text(c.agent.name).font(.headline)
          Text(c.agent.folder ?? s.host.label).textSelection(.enabled)
          Text(c.agent.state)
          if let d = c.details {
            if let used = d.used, let window = d.window { Text("\(used) of \(window) tokens") }
            if let bytes = d.instructions, let tools = d.tools {
              Text("\(bytes) instruction bytes · \(tools) tools")
            }
          }
        }.padding(16)
      }
      Spacer(minLength: 0)
      if let n = c.details?.questions.count, n > 0 {
        Button("?  \(n)") { choices.toggle() }.foregroundStyle(.yellow)
          .popover(isPresented: $choices) {
            VStack(alignment: .leading) {
              ForEach(c.details?.questions ?? []) { q in
                Button(q.title) {
                  if c.answering != q.id { c.answerDraft = "" }
                  c.answering = q.id
                  choices = false
                  focus.wrappedValue = id
                }.padding(6)
              }
            }.padding(10).frame(width: 290)
          }
      }
      if let left = c.details?.left { Text(left) }
      StartMenu(lead: s)
    }.font(.system(size: 11.5, weight: .medium)).foregroundStyle(Color.dim)
      .padding(.horizontal, 19).frame(height: 37).frame(maxWidth: 800)
  }
  func ask(_ q: Question) -> some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 8) {
        HStack {
          Text(q.title).bold()
          Spacer()
          Icon("xmark", "Set aside") { c.answering = nil }
        }
        Text(q.body).foregroundStyle(.secondary)
        ForEach(Array(q.options.enumerated()), id: \.offset) { i, o in
          Button {
            c.submit(String(i + 1), answer: q.id)
          } label: {
            VStack(alignment: .leading) {
              Text("\(i+1)  " + o.label + (o.recommended ? " · Recommended" : ""))
              Text(o.explanation).foregroundStyle(.secondary)
            }.padding(6).frame(maxWidth: .infinity, alignment: .leading)
          }.disabled(c.sending || !desk.hosts.contains(s.host) || desk.errors[s.host] != nil)
        }
      }.padding(14)
    }.background(.yellow.opacity(0.055))
  }
}
struct Margin: View {
  @Environment(Desk.self) var desk
  let c: Conversation
  var s: Session { c.session }
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 15) {
        HStack {
          Text("Margin").font(.headline)
          Spacer()
          Icon("xmark", "Hide margin") { desk.margin = false }
        }
        Text(s.agent.name).foregroundStyle(.secondary)
        ForEach(Array((c.details?.notes ?? []).enumerated()), id: \.offset) { _, note in
          VStack(alignment: .leading, spacing: 8) {
            Label(note.title, systemImage: note.kind == "pinned" ? "pin.fill" : "note.text").bold()
            Text(note.body).textSelection(.enabled).lineSpacing(4)
          }.frame(maxWidth: .infinity, alignment: .leading).padding(12).background(
            .white.opacity(0.05), in: .rect(cornerRadius: 10))
        }
        if c.details?.notes.isEmpty != false { Text("No notes loaded").foregroundStyle(.secondary) }
        if s.agent.lead {
          Button {
            desk.show(.tasks(s))
          } label: {
            Label("Open tasks alongside", systemImage: "checklist").padding(6)
          }
        }
      }.padding(14)
    }.background(Color(hex: 0x293942))
  }
}
