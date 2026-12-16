import SwiftUI

@MainActor @Observable
final class Desk {
  var layout: Layout
  var hosts: [Host] = [.sample]
  var leads: [Host: [Session]] = [.sample: Demo.leads]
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
  private let defaults = UserDefaults.standard
  init() {
    if let data = defaults.data(forKey: "layout"),
      let saved = try? JSONDecoder().decode(Layout.self, from: data), saved.valid
    {
      layout = saved
      layout.mergeLaunchers()
      if layout.tabs.count != saved.tabs.count { save() }
    } else {
      layout = Demo.layout
    }
  }

  var motion: Animation? { reduce ? nil : .spring(duration: 0.32, bounce: 0.035) }
  func save() { defaults.set(try? JSONEncoder().encode(layout), forKey: "layout") }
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
