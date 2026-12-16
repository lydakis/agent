import SwiftUI

struct AddMenu: View {
  @Environment(Desk.self) var desk
  @FocusState var searching: Bool
  @State var query = ""
  var body: some View {
    VStack(alignment: .leading, spacing: 4) {
      TextField("Find an agent", text: $query).focused($searching).textFieldStyle(.plain).padding(
        10)
      Divider()
      if query.isEmpty {
        ForEach([Page.picker, .projects, .sky, .commons], id: \.self) { page in
          Button {
            desk.show(page)
          } label: {
            HStack {
              page.icon.frame(width: 23)
              Text(page == .picker ? "Agent" : page.title)
              Spacer()
            }.padding(8)
          }
        }
        Divider()
      }
      ScrollView {
        ForEach(desk.hosts, id: \.self) { host in
          ForEach(
            (desk.leads[host] ?? []).filter {
              query.isEmpty || $0.agent.name.localizedCaseInsensitiveContains(query)
            }, id: \.self
          ) { s in
            Button {
              desk.show(.chat(s))
            } label: {
              HStack {
                Page.chat(s).icon
                Text(s.agent.display)
                Spacer()
                Text(s.host.label).foregroundStyle(.secondary)
              }.padding(8)
            }
          }
        }
      }.frame(height: 160)
    }.padding(8).frame(width: 268).buttonStyle(Hover()).onAppear { searching = true }
  }
}

struct AgentPicker: View {
  @Environment(Desk.self) var desk
  let id: UUID
  @State var query = ""
  var focus: FocusState<UUID?>.Binding
  var rows: [ProjectLine] {
    desk.hosts.reversed().flatMap { ProjectLine.rows(desk.leads[$0] ?? []) }.filter {
      query.isEmpty || $0.session.agent.name.localizedCaseInsensitiveContains(query)
        || $0.session.agent.display.localizedCaseInsensitiveContains(query)
    }
  }
  var choices: [Session] { rows.map(\.session) }
  var browse: Bool {
    !desk.layout.current.visible.contains { $0.page == .projects }
  }
  var body: some View {
    ZStack {
      RadialGradient(
        colors: [Color.cyan.opacity(0.055), .clear], center: .center, startRadius: 0, endRadius: 260
      )
      GeometryReader { area in
        let compact = area.size.height < 650
        VStack(spacing: compact ? 12 : 28) {
          if let url = Bundle.main.url(forResource: "Portrait", withExtension: "png"),
            let portrait = NSImage(contentsOf: url)
          {
            Image(nsImage: portrait).resizable().interpolation(.none).frame(width: 80, height: 80)
              .shadow(color: .black.opacity(0.13), radius: 4, y: 3).accessibilityLabel("Sonny")
          }
          VStack(alignment: .leading, spacing: 23) {
            HStack(spacing: 10) {
              Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
              TextField("Find a lead…", text: $query).textFieldStyle(.plain).focused(
                focus, equals: id
              )
              .onChange(of: desk.startFocus) {
                if desk.layout.current.isLauncher { focus.wrappedValue = id }
              }
              .onSubmit { if let first = choices.first { desk.show(.chat(first), in: id) } }
            }.font(.system(size: 16)).padding(.horizontal, 7).padding(.top, 7)
            if !browse && !query.isEmpty {
              ForEach(choices.prefix(5), id: \.self) { s in
                Button {
                  desk.show(.chat(s), in: id)
                } label: {
                  HStack {
                    Page.chat(s).icon
                    Text(s.agent.display)
                    Spacer()
                    Text(s.host.label).foregroundStyle(.secondary)
                  }.padding(5)
                }
              }
              if choices.isEmpty { Text("No matching leads").foregroundStyle(.secondary) }
            }
            HStack {
              Button {
                desk.show(.projects, in: id)
              } label: {
                Label("Projects", systemImage: "square.grid.2x2").padding(.horizontal, 12).frame(
                  height: 31
                )
                .overlay(Capsule().strokeBorder(.white.opacity(0.12)))
              }.buttonStyle(Hover(radius: 16))
              Spacer()
              Icon("desktopcomputer", "Connect a host") { desk.dialogs = .hosts }
              Button {
                if let first = choices.first { desk.show(.chat(first), in: id) }
              } label: {
                Image(systemName: "arrow.up").font(.system(size: 16, weight: .semibold)).frame(
                  width: 32, height: 32)
              }.buttonStyle(Hover(radius: 16, fill: .white.opacity(0.08))).disabled(choices.isEmpty)
            }.foregroundStyle(.white.opacity(0.7))
          }.padding(14).background(Color.surface, in: .rect(cornerRadius: 20))
            .overlay(
              RoundedRectangle(cornerRadius: 20).strokeBorder(.white.opacity(0.10), lineWidth: 0.6)
            )
            .shadow(color: .black.opacity(0.12), radius: 4, y: 2)
          HStack(spacing: 12) {
            ForEach([Page.projects, .sky, .commons], id: \.self) { page in
              Button {
                desk.show(page, in: id)
              } label: {
                VStack(spacing: 12) {
                  page.icon.font(.system(size: 30, weight: .medium)).shadow(
                    color: .black.opacity(0.22), radius: 2, y: 2
                  ).frame(height: 35)
                  Text(page.title).font(.system(size: 12, weight: .medium))
                }.frame(width: 73, height: 84)
              }.buttonStyle(Hover(radius: 13, zoom: true))
            }
          }
          if desk.hosts.isEmpty {
            Button("Connect to Sonny…") { desk.dialogs = .hosts }.buttonStyle(.borderedProminent)
          } else if browse {
            VStack(spacing: 5) {
              HStack {
                Text("Projects").fontWeight(.medium)
                Spacer()
                Button("View all") { desk.show(.projects, in: id) }
                  .foregroundStyle(Color.ink)
              }.font(.system(size: 12)).foregroundStyle(Color.dim).padding(.horizontal, 9)
              ScrollView {
                LazyVStack(spacing: 1) {
                  if rows.isEmpty { Text("No matching leads").foregroundStyle(.secondary) }
                  ForEach(rows) { row in
                    let s = row.session
                    Button {
                      desk.show(.chat(s), in: id)
                    } label: {
                      HStack(spacing: 9) {
                        Page.chat(s).icon.frame(width: 17)
                        Text(s.agent.display).lineLimit(1)
                        if s.agent.role != "lead" {
                          Text(s.agent.role).font(.caption).foregroundStyle(Color.dim)
                        }
                        Spacer(minLength: 2)
                        if desk.hosts.count > 1 {
                          Text(s.host.label).font(.caption).foregroundStyle(Color.dim)
                        }
                        Image(systemName: "arrow.up.right").font(.system(size: 10)).foregroundStyle(
                          Color.dim)
                      }.padding(.horizontal, 9).frame(height: 31)
                    }.padding(.leading, CGFloat(min(3, row.depth)) * 14)
                  }
                }
              }.frame(height: max(62, min(160, area.size.height - 370)))
            }.frame(maxWidth: 440)
          }
        }.frame(maxWidth: 650).padding(.horizontal, 13)
          .frame(maxWidth: .infinity, maxHeight: .infinity).offset(
            y: browse ? (compact ? 0 : -22) : -41)
      }
    }
  }
}

struct Projects: View {
  let id: UUID
  var focus: FocusState<UUID?>.Binding
  @Environment(Desk.self) var desk
  @State var query = ""
  @State var open: Set<Session> = [Demo.session(0)]
  @State var idle: Set<Host> = []
  @State var others: Set<Host> = []
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 12) {
        HStack {
          Text("Projects").font(.system(size: 23, weight: .semibold))
          Spacer()
          Icon("plus", "Connect a host") { desk.dialogs = .hosts }
        }
        HStack {
          Image(systemName: "magnifyingglass")
          TextField("Search projects and leads", text: $query).focused(focus, equals: id)
            .textFieldStyle(.plain)
        }.foregroundStyle(.secondary).padding(9).background(
          .black.opacity(0.12), in: .rect(cornerRadius: 9))
        if desk.hosts.isEmpty { Button("Connect to Sonny…") { desk.dialogs = .hosts } }
        ForEach(desk.hosts.reversed(), id: \.self) { host in
          HStack {
            Image(systemName: "desktopcomputer")
            Text(host.label).fontWeight(.medium)
            Spacer()
            if desk.loading.contains(host) { ProgressView().controlSize(.small) }

          }.foregroundStyle(Color.dim).padding(.top, 9)
          if let error = desk.errors[host] {
            Text(error).foregroundStyle(.orange).textSelection(.enabled)
          }
          if let pins = desk.pins[host], !pins.isEmpty {
            Text("Pinned agents").foregroundStyle(Color.dim)
            ForEach(Array(pins.enumerated()), id: \.element.id) { index, pin in
              HStack {
                Button("\(index+1)  " + (pin.session?.agent.display ?? pin.name)) {
                  if let target = pin.session { desk.visit(target) }
                }.disabled(pin.session == nil)
                Spacer()
                Icon("pin.slash", "Unpin agent") { desk.changePin(pin, remove: true) }
              }
            }
          }
          let all = desk.leads[host] ?? []
          if all.isEmpty && !desk.loading.contains(host) {
            Text("No leads loaded").foregroundStyle(.secondary)
          }
          let rows = ProjectLine.rows(all)
          let primary = rows.filter { $0.session.agent.name.hasSuffix(".lead") }
          let more = rows.filter { !$0.session.agent.name.hasSuffix(".lead") }
          let quiet = Set(
            primary.enumerated().compactMap { i, row in
              row.session.agent.idle == true && row.session.agent.role != "superlead"
                && !primary.dropFirst(i + 1).prefix(while: { $0.depth > row.depth }).contains(
                  where: { $0.session.agent.idle != true })
                ? row.session : nil
            })
          group(primary.filter { !quiet.contains($0.session) })
          if !more.isEmpty {
            fold(
              host, label: "\(more.count) other lead" + (more.count == 1 ? "" : "s"), open: $others)
            if others.contains(host) || !query.isEmpty { group(more) }
          }
          if !quiet.isEmpty {
            fold(
              host, label: "\(quiet.count) idle project" + (quiet.count == 1 ? "" : "s"),
              open: $idle)
            if idle.contains(host) || !query.isEmpty {
              group(primary.filter { quiet.contains($0.session) })
            }
          }
        }
      }.padding(21).frame(maxWidth: 740)
    }.clipped().background(Dots())
  }
  func fold(_ host: Host, label: String, open: Binding<Set<Host>>) -> some View {
    Button {
      withAnimation(desk.motion) {
        if open.wrappedValue.contains(host) {
          open.wrappedValue.remove(host)
        } else {
          open.wrappedValue.insert(host)
        }
      }
    } label: {
      Label(label, systemImage: open.wrappedValue.contains(host) ? "chevron.down" : "chevron.right")
        .foregroundStyle(Color.dim).padding(8)
    }
  }
  func group(_ rows: [ProjectLine]) -> some View {
    ForEach(rows) { row in
      if query.isEmpty
        || (row.session.agent.display + row.session.agent.name).localizedCaseInsensitiveContains(
          query)
      {
        project(row.session, depth: row.depth)
      }
    }
  }
  func project(_ s: Session, depth: Int) -> some View {
    return VStack(alignment: .leading, spacing: 4) {
      HStack(spacing: 2) {
        Icon(
          open.contains(s) ? "chevron.down" : "chevron.right", "Show tasks for " + s.agent.display
        ) {
          withAnimation(desk.motion) {
            if open.contains(s) { open.remove(s) } else { open.insert(s) }
          }
        }
        Button {
          desk.visit(s)
        } label: {
          HStack(spacing: 9) {
            Page.chat(s).icon.frame(width: 19)
            Text(s.agent.display).font(.system(size: 14, weight: .semibold)).lineLimit(1)
            Spacer(minLength: 2)
            Text(s.agent.role.capitalized).font(.system(size: 11)).foregroundStyle(Color.dim)
          }.padding(.vertical, 8)
        }.help(s.agent.name).contextMenu { PinAction(s: s) }
        StartMenu(lead: s)
        Icon("rectangle.split.2x1", "Open alongside") { desk.visit(s, beside: true) }
      }
      if open.contains(s) {
        TaskRows(lead: s, limit: 5).padding(.leading, 26).padding(.bottom, 4)
      }
      Divider().opacity(0.5)
    }.padding(.leading, Double(min(depth, 3)) * 12)
  }
}

struct TaskPage {
  let matches: Int
  let start: Int
  let rows: ArraySlice<Session>
  init(_ list: [Session], query: String, offset: Int, limit: Int) {
    let filtered =
      query.isEmpty
      ? list
      : list.filter {
        ($0.agent.name + " " + $0.agent.display).localizedCaseInsensitiveContains(query)
      }
    let ordered = ["Failed", "Working", "Idle", "Done"].flatMap { state in
      filtered.filter { $0.agent.state == state }
    }
    matches = ordered.count
    start = min(offset, max(0, (matches - 1) / limit) * limit)
    rows = ordered.dropFirst(start).prefix(limit)
  }
}

struct TaskRows: View {
  @Environment(Desk.self) var desk
  let lead: Session
  var limit = 20
  @State private var offset = 0
  @State private var query = ""
  var body: some View {
    LazyVStack(alignment: .leading, spacing: 4) {
      if !desk.hosts.contains(lead.host) {
        Button("Connect to " + lead.host.label) { desk.connect(lead.host) }
      }
      if let error = desk.taskErrors[lead] { Text(error).foregroundStyle(.orange) }
      if let list = desk.tasks[lead] {
        let page = TaskPage(list, query: query, offset: offset, limit: limit)
        if list.count > limit || desk.cursor[lead] != nil {
          TextField("Filter \(list.count) loaded tasks", text: $query).textFieldStyle(
            .roundedBorder
          )
          .onChange(of: query) { offset = 0 }
        }
        if page.matches == 0 {
          Text(query.isEmpty ? "No tasks" : "No matches in loaded tasks").foregroundStyle(
            .secondary)
        }
        ForEach(page.rows, id: \.self) { s in
          let state = s.agent.state
          Button {
            desk.visit(s, beside: true)
          } label: {
            HStack(spacing: 9) {
              Image(
                systemName: s.agent.running
                  ? "circle.dotted"
                  : s.agent.closed
                    ? "checkmark.circle" : state == "Failed" ? "exclamationmark.circle" : "circle"
              )
              .foregroundStyle(s.agent.running ? Color.cyan : s.agent.closed ? .mint : .dim)
              Text(s.agent.display).lineLimit(2)
              Spacer(minLength: 0)
              if let count = s.agent.questions, count > 0 {
                Text("? \(count)").foregroundStyle(.yellow)
              }
              Text(state).font(.system(size: 11)).foregroundStyle(.secondary)
            }.padding(.horizontal, 7).padding(.vertical, 8).contentShape(.rect)
          }.help("Open " + s.agent.name + " alongside")
            .contextMenu {
              Button("Go to task") { desk.visit(s) }
              PinAction(s: s)
            }
        }
        if page.matches > limit || desk.cursor[lead] != nil {
          HStack(spacing: 3) {
            if page.matches > 0 {
              Text("\(page.start+1)–\(page.start+page.rows.count) of \(page.matches)")
                .monospacedDigit()
            }
            Spacer(minLength: 0)
            if desk.cursor[lead] != nil { Button("Load more") { desk.loadTasks(lead, more: true) } }
            Icon("chevron.left", "Previous tasks") { offset = max(0, page.start - limit) }.disabled(
              page.start == 0)
            Icon("chevron.right", "Next tasks") { offset = page.start + limit }.disabled(
              page.start + limit >= page.matches)
          }.foregroundStyle(Color.dim).font(.caption)
        }
      }
      if desk.fetching.contains(lead) { ProgressView().controlSize(.small) }
    }.onAppear { desk.watch(lead) }.onDisappear { desk.unwatch(lead) }
  }
}

struct Tasks: View {
  @Environment(Desk.self) var desk
  let lead: Session
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 16) {
        HStack {
          Text(lead.agent.display).font(.title2.bold())
          Spacer()
          StartMenu(lead: lead)
        }
        Button {
          desk.visit(lead)
        } label: {
          Label("Go to \(lead.agent.name)", systemImage: "arrow.turn.up.left").padding(6)
        }
        Divider()
        TaskRows(lead: lead)
      }.padding(20).frame(maxWidth: 660)
    }.clipped().background(Dots())
  }
}
