import SwiftUI

struct Sky: View {
  @Environment(Desk.self) var desk
  @State var host = Host.sample
  var body: some View {
    VStack {
      HStack {
        Text("Fleet snapshot").font(.headline)
        Spacer()
        HostMenu(host: $host)
        Icon("arrow.clockwise", "Refresh leads") { desk.reload(host) }
      }.padding(16)
      let leads = desk.leads[host] ?? []
      if let error = desk.errors[host] { Text(error) }
      ScrollView {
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
            if desk.tasks[lead] == nil { Button("Show tasks") { desk.loadTasks(lead) } }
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
          }.padding(16).onAppear { if host == .sample { desk.loadTasks(lead) } }
          Divider()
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
      .onAppear { host = desk.hosts.last ?? .sample }
  }
}

struct Commons: View {
  @State var host = Host.sample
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
          Icon("arrow.clockwise", "Refresh threads") { select(thread) }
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
    }.onChange(of: host) { select(nil) }
      .task(id: request) {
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
          topics += r.threads ?? []
          posts += r.posts ?? []
          next = r.next
        } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
      }
  }
  func select(_ name: String?) {
    thread = name
    offset = nil
    next = nil
    error = nil
    topics = []
    posts = []
    request = UUID()
  }
}
