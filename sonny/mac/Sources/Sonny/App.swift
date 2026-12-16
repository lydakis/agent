import SwiftUI

@main struct SonnyApp: App {
  @State private var desk = Desk()
  var body: some Scene {
    Window("Sonny", id: "main") {
      Shell().environment(desk).preferredColorScheme(.dark)
        .frame(minWidth: 820, minHeight: 540)
        .ignoresSafeArea()
    }
    .windowStyle(.hiddenTitleBar)
    .windowToolbarStyle(.unified)
    .defaultSize(width: 1404, height: 876)
    .commands {
      CommandGroup(replacing: .newItem) {
        Button("New Tab") { desk.start() }.keyboardShortcut("t")
        Button("Add Pane") { desk.add = true }.keyboardShortcut("t", modifiers: [.command, .shift])
        Button("Close Pane") { desk.close(desk.layout.current.focus) }.keyboardShortcut("w")
      }
      CommandMenu("Workspace") {
        Button("Pin or Unpin Tab") { desk.edit { $0.current.pinned.toggle() } }.keyboardShortcut(
          "d")
        Button("Find Tab") { desk.dialogs = .find }.keyboardShortcut("k")
        Button("Projects") { desk.projects() }.keyboardShortcut("p", modifiers: [.command, .shift])
        Button("Toggle Sidebar") { desk.edit { $0.sidebar.toggle() } }.keyboardShortcut(
          "s", modifiers: [.command, .shift])
        Button("Minimize Pane") { desk.minimize(desk.layout.current.focus) }
          .keyboardShortcut("m", modifiers: [.command, .shift])
        Button("Hosts…") { desk.dialogs = .hosts }
      }
    }
  }
}

struct Shell: View {
  @Environment(Desk.self) var desk
  @Environment(\.accessibilityReduceMotion) var reduce
  var body: some View {
    @Bindable var desk = desk
    ZStack(alignment: .topLeading) {
      LinearGradient(
        colors: [Color(hex: 0x283944), Color(hex: 0x304550)], startPoint: .top, endPoint: .bottom)
      Color.clear.frame(height: 50).contentShape(.rect).gesture(WindowDragGesture())
      if desk.layout.sidebar {
        Sidebar().frame(width: 190).padding(.top, 50)
          .transition(reduce ? .identity : .move(edge: .leading).combined(with: .opacity))
      }
      Stage(tab: desk.layout.current).id(desk.layout.selection)
        .padding(.leading, desk.layout.sidebar ? 190 : 5).padding([.trailing, .bottom], 5)
      Icon("sidebar.left", "Toggle sidebar") { desk.edit { $0.sidebar.toggle() } }
        .foregroundStyle(Color.dim).padding(.leading, 91).padding(.top, 12)
    }
    .overlay(alignment: .topLeading) {
      WindowButtons().frame(width: 61, height: 16).padding(.leading, 18).padding(.top, 18)
    }
    .foregroundStyle(Color.ink)
    .buttonStyle(Hover())
    .task { await desk.prepare() }
    .onChange(of: desk.liveMargin, initial: true) { old, new in
      if let old, old.host != new?.host { desk.watchMargin(old.host, nil) }
      if let new { desk.watchMargin(new.host, new) }
    }
    .onChange(of: reduce, initial: true) { desk.reduce = reduce }
    .alert(
      "Agent pins",
      isPresented: Binding(get: { desk.pinError != nil }, set: { if !$0 { desk.pinError = nil } })
    ) {
      Button("OK") { desk.pinError = nil }
    } message: {
      Text(desk.pinError ?? "")
    }
    .sheet(item: $desk.dialogs) { dialog in DialogView(dialog: dialog).environment(desk) }
  }
}

struct DialogView: View {
  @Environment(Desk.self) var desk
  @Environment(\.dismiss) var dismiss
  let dialog: Desk.Dialog
  @State var text = ""
  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      switch dialog {
      case .rename:
        Text("Rename workspace").font(.headline)
        TextField("Title", text: $text).onSubmit {
          desk.edit { $0.current.name = text }
          dismiss()
        }
        .onAppear { text = desk.layout.current.title }
      case .hosts:
        Text("Connect to Sonny").font(.title2.bold())
        if desk.demo {
          Text("Demo is offline. Launch normally to connect.")
        } else {
          Text("Choose an existing Sonny host. Connected hosts reconnect when you open the app.")
            .foregroundStyle(.secondary)
          ForEach(desk.hosts, id: \.self) { host in
            HStack {
              Text(host.label)
              Spacer()
              Button("Disconnect") { desk.disconnect(host) }
            }
            if let error = desk.errors[host] { Text(error).foregroundStyle(.orange) }
          }
          if !desk.hosts.contains(.local) { Button("This Mac") { connect(.local) } }
          if let error = desk.settingsError { Text(error).foregroundStyle(.orange) }
          ForEach(desk.destinations) { destination in
            if !desk.hosts.contains(.ssh(destination.host)) {
              Button(destination.name + " · " + destination.host) {
                connect(.ssh(destination.host))
              }
            }
          }
          HStack {
            TextField("SSH config alias", text: $text)
            Button("Connect") { connect(.ssh(text)) }.disabled(!Bridge.validAlias(text))
          }
        }
      case .find:
        TextField("Find a tab or pane", text: $text)
        ScrollView {
          ForEach(
            desk.layout.tabs.filter { !$0.isLauncher }.filter {
              text.isEmpty
                || ([$0.title] + $0.panes.map(\.page.title)).joined(separator: " ")
                  .localizedCaseInsensitiveContains(text)
            }
          ) { tab in
            Button {
              desk.select(tab.id)
              dismiss()
            } label: {
              HStack {
                StackIcon(tab: tab)
                Text(tab.title)
                Spacer()
                Text("\(tab.panes.count)").foregroundStyle(.secondary)
              }.padding(7)
            }.buttonStyle(Hover())
          }
        }.frame(height: 250)
      }
      HStack {
        Spacer()
        Button("Done") {
          if dialog == .rename { desk.edit { $0.current.name = text } }
          dismiss()
        }
      }
    }.padding(22).frame(width: 400)
  }
  func connect(_ host: Host) {
    desk.connect(host)
    dismiss()
    desk.projects()
  }
}

// Leave the full-size content view in charge of title-bar hit testing.
// Standard AppKit controls keep their normal actions and accessibility.
struct WindowButtons: NSViewRepresentable {
  final class Controls: NSView {
    override func viewDidMoveToWindow() {
      guard let window, subviews.isEmpty else { return }
      let kinds: [NSWindow.ButtonType] = [.closeButton, .miniaturizeButton, .zoomButton]
      window.isMovableByWindowBackground = false
      for (i, kind) in kinds.enumerated() {
        guard let button = NSWindow.standardWindowButton(kind, for: window.styleMask) else {
          continue
        }
        window.standardWindowButton(kind)?.isHidden = true
        button.setFrameOrigin(NSPoint(x: 23 * i, y: 1))
        button.target = window
        button.action =
          [
            #selector(NSWindow.performClose(_:)), #selector(NSWindow.performMiniaturize(_:)),
            #selector(NSWindow.toggleFullScreen(_:)),
          ][i]
        addSubview(button)
      }
    }
  }
  func makeNSView(context: Context) -> Controls { Controls() }
  func updateNSView(_ view: Controls, context: Context) {}
}
