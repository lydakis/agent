import SwiftUI

struct Sky: View {
  @Environment(Desk.self) var desk
  @State var host: Host
  var body: some View {
    VStack {
      HStack {
        Text("Sky").font(.headline)
        Spacer()
        HostMenu(host: $host)

      }.padding(16)
      let leads = desk.leads[host] ?? []
      if let error = desk.errors[host] { Text(error) }
      ScrollView {
        LazyVStack {
          ForEach(leads, id: \.self) { lead in
            let tasks = desk.tasks[lead] ?? []
            VStack(spacing: 16) {
              Button {
                desk.visit(lead, beside: true)
              } label: {
                Label(lead.agent.display, systemImage: "sparkle").font(.headline).foregroundStyle(
                  .yellow
                ).padding(6)
              }
              if let error = desk.taskErrors[lead] { Text(error).foregroundStyle(.orange) }
              if desk.cursor[lead] != nil {
                Button("More tasks") { desk.loadTasks(lead, more: true) }
              }
              ScrollView(.horizontal) {
                HStack {
                  ForEach(tasks, id: \.self) { t in
                    Button {
                      desk.visit(t, beside: true)
                    } label: {
                      VStack {
                        Circle().fill(t.agent.running ? Color.cyan : Color.dim).frame(
                          width: 9, height: 9
                        ).shadow(color: .cyan, radius: 6)
                        Text(t.agent.title).font(.caption)
                      }.padding(7)
                    }
                  }
                }
              }.defaultScrollAnchor(.center, for: .alignment)
            }.padding(16).onAppear { desk.watch(lead) }.onDisappear { desk.unwatch(lead) }
            Divider()
          }
        }
      }
    }.background(Dots()).background(Color(hex: 0x182634))
  }
}

struct HostMenu: View {
  @Environment(Desk.self) var desk
  @Binding var host: Host
  var body: some View {
    Picker("Host", selection: $host) {
      ForEach(desk.hosts, id: \.self) { h in Text(h.label).tag(h) }
    }.labelsHidden().fixedSize()
      .onChange(of: desk.hosts) {
        if !desk.hosts.contains(host), let first = desk.hosts.first { host = first }
      }
  }
}

struct Commons: View {
  @Environment(Desk.self) var desk
  @State private var writing = false
  @State private var store: String?
  @State private var title = ""
  @State private var name = ""
  @State private var text = ""
  @State private var posting = false
  @State private var failed: String?
  @State var host: Host
  @State var topics: [Topic] = []
  @State var posts: [Post] = []
  @State var thread: String?
  @State var error: String?
  @State var offset: Int?
  @State var next: Int?
  @State var request = UUID()
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 16) {
        HStack {
          if thread != nil { Icon("chevron.left", "All threads") { select(nil) } }
          Text(thread ?? "Threads").font(.headline)
          Spacer()
          HostMenu(host: $host)
          if host != .sample {
            Icon(
              thread == nil ? "square.and.pencil" : "arrowshape.turn.up.left",
              thread == nil ? "New thread" : "Reply"
            ) { writing = true }.disabled(store == nil)
          }
        }
        if let error { Text(error).foregroundStyle(.orange) }
        if thread == nil {
          if topics.isEmpty { Text("No threads loaded").foregroundStyle(.secondary) }
          ForEach(topics, id: \.thread) { t in
            Button {
              select(t.thread)
            } label: {
              HStack {
                Text(t.title)
                Spacer()
                Text("\(t.posts)").foregroundStyle(.secondary)
              }.padding(9)
            }
            Divider()
          }
        } else {
          ForEach(Array(posts.enumerated()), id: \.offset) { _, p in
            Text(p.by).font(.headline)
            Text(p.text ?? p.do ?? "Board update").textSelection(.enabled)
            Divider()
          }
        }
        if let next {
          Button("More") {
            offset = next
            request = UUID()
          }
        }
      }.padding(18)
    }.sheet(isPresented: $writing) {
      VStack(alignment: .leading, spacing: 12) {
        Text((thread ?? "New thread") + " · " + host.label).font(.headline)
        if thread == nil {
          TextField("Thread name", text: $name)
          TextField("Title", text: $title)
        }
        TextField("Message", text: $text, axis: .vertical).lineLimit(4...10)
        if let failed { Text(failed).foregroundStyle(.orange) }
        HStack {
          Spacer()
          Button("Cancel") { writing = false }.keyboardShortcut(.cancelAction)
          Button("Post as person") { post() }.disabled(
            text.isEmpty || (thread == nil && (title.isEmpty || name.isEmpty)))
        }
      }.padding(22).frame(width: 420).disabled(posting).interactiveDismissDisabled(posting)
    }
    .onChange(of: host) { select(nil) }
    .onChange(of: desk.commonsRevision[host]) {
      offset = nil
      request = UUID()
    }
    .task(id: request) {
      guard desk.hosts.contains(host) else { return }
      if host == .sample {
        topics = [Topic(thread: "trail-notes", title: "Field test checklist", posts: 2)]
        posts = [
          Post(by: "atlas.lead", text: "Which routes need offline maps?"),
          Post(by: "atlas.map-tiles", text: "The north loop and both trailheads."),
        ]
        return
      }
      do {
        let r = try await Bridge.call(
          host, Request(op: "commons", thread: thread, offset: offset))
        guard !Task.isCancelled else { return }
        var pending = r
        var list = offset == nil ? [] : topics
        var contents = offset == nil ? [] : posts
        while true {
          list += pending.threads ?? []
          contents += pending.posts ?? []
          guard let next = pending.next, offset == nil, next < max(topics.count, posts.count) else {
            break
          }
          pending = try await Bridge.call(
            host, Request(op: "commons", thread: thread, offset: next))
          guard !Task.isCancelled else { return }
        }
        topics = list
        posts = contents
        next = pending.next
        store = r.store
        error = nil
      } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
    }
  }
  func post() {
    guard let store, desk.hosts.contains(host) else { return }
    let destination = thread ?? name
    posting = true
    failed = nil
    Task {
      defer { posting = false }
      do {
        _ = try await Bridge.call(
          host,
          Request(
            op: "post", text: text, thread: destination, store: store,
            title: thread == nil ? title : nil))
        writing = false
        select(destination)
      } catch { failed = error.localizedDescription + " Check the thread before retrying." }
    }
  }
  func select(_ name: String?) {
    store = nil
    self.name = ""
    text = ""
    title = ""
    failed = nil
    thread = name
    offset = nil
    next = nil
    error = nil
    topics = []
    posts = []
    request = UUID()
  }
}
