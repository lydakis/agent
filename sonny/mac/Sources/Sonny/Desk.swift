import SwiftUI

@MainActor @Observable
final class Desk {
  var layout: Layout
  var hosts: [Host] = []
  var destinations: [Address] = []
  var settingsError: String?
  var commonsRevision: [Host: Int] = [:]
  var retry: [Host: Task<Void, Never>] = [:]
  var delays: [Host: Int] = [:]
  var pendingHosts: Set<Host> = []
  var pendingTasks: Set<Session> = []
  var watching: [Session: Int] = [:]
  var prepared = false
  let demo: Bool
  var leads: [Host: [Session]] = [:]
  var loading: Set<Host> = []
  var errors: [Host: String] = [:]
  var tasks: [Session: [Session]] = [:]
  var cursor: [Session: String] = [:]
  var fetching: Set<Session> = []
  var taskErrors: [Session: String] = [:]
  var conversations: [Session: Conversation] = [:]
  var dialogs: Dialog?
  var pins: [Host: [Pin]] = [:]
  var editingPins: Set<Host> = []
  var pinError: String?
  @ObservationIgnored let paneBounds = NSMapTable<NSUUID, NSView>.strongToWeakObjects()
  var thumbnails: [UUID: NSImage] = [:]
  var add = false
  var margin = false
  var marginSession: Session? {
    guard margin, let pane = layout.current.visible.first(where: { $0.id == layout.current.focus }),
      case .chat(let session) = pane.page
    else { return nil }
    return session
  }
  var reduce = false
  enum Dialog: String, Identifiable {
    case hosts, find, rename
    var id: String { rawValue }
  }
  let defaults: UserDefaults
  init(defaults: UserDefaults = .standard, demo: Bool = CommandLine.arguments.contains("--demo")) {
    self.defaults = defaults
    self.demo = demo
    let first = Workspace([.picker])
    layout = Layout(tabs: [first], selection: first.id)
    if demo {
      layout = Demo.layout
      hosts = [.sample]
      leads = [.sample: Demo.leads]
    } else if let data = defaults.data(forKey: "liveLayout"),
      let saved = try? JSONDecoder().decode(Layout.self, from: data), saved.valid
    {
      layout = saved
      layout.mergeLaunchers()
    }
  }
  func prepare() async {
    guard !prepared, !demo else { return }
    prepared = true
    Bridge.changed = { [weak self] host, frame in self?.receive(host, frame) }
    Bridge.disconnected = { [weak self] host, error in self?.lost(host, error) }
    do {
      destinations = try await Bridge.destinations()
      Bridge.addresses = destinations
    } catch { settingsError = error.localizedDescription }
    if let data = defaults.data(forKey: "liveHosts"),
      let saved = try? JSONDecoder().decode([Host].self, from: data)
    {
      for host in saved where host != .sample { connect(host) }
    }
  }
  var motion: Animation? { reduce ? nil : .spring(duration: 0.32, bounce: 0.035) }
  func save() { if !demo { defaults.set(try? JSONEncoder().encode(layout), forKey: "liveLayout") } }
  func edit(_ action: (inout Layout) -> Void) {
    withAnimation(motion) {
      action(&layout)
      layout.mergeLaunchers()
    }
    if !thumbnails.isEmpty {
      let tray = Set(layout.tabs.flatMap(\.tray).map(\.id))
      thumbnails = thumbnails.filter { tray.contains($0.key) }
    }
    save()
  }
  var startFocus = 0
  func start() {
    add = false
    edit { $0.newTab() }
    startFocus += 1
  }
  func select(_ id: UUID) {
    guard layout.tabs.contains(where: { $0.id == id }) else { return }
    layout.selection = id
    save()
  }
  func focus(_ id: UUID) {
    guard layout.current.focus != id, layout.current.visible.contains(where: { $0.id == id }) else {
      return
    }
    layout.current.focus = id
    save()
  }
  func show(_ page: Page, in pane: UUID? = nil) {
    add = false
    edit { l in
      if let pane, let i = l.current.panes.firstIndex(where: { $0.id == pane }) {
        l.current.panes[i].page = page
        l.current.focus = pane
      } else {
        l.current.add(page)
      }
    }
  }
  func close(_ id: UUID) {
    guard layout.current.panes.contains(where: { $0.id == id }) else { return }
    edit { l in
      if l.current.panes.count == 1 { l.closeTab(l.selection) } else { l.current.close(id) }
    }
  }
}
