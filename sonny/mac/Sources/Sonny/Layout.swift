import Foundation

enum Host: Codable, Hashable {
  case sample, local
  case ssh(String)
  var label: String {
    switch self {
    case .sample: "Demo"
    case .local: "This Mac"
    case .ssh(let name): name
    }
  }
}

struct Agent: Codable, Hashable {
  let name: String
  let id: Int64
  let project: String
  let lead: Bool
  let model: String?
  var running = false
  var closed = false
  var status: String?
  var questions: Int?
  var failed: Int?
  var working: Int?
  var idle: Bool?
  var profile: String?
  var folder: String?
  var owner: String?
  var parent: Int64?
  var titleText: String?
  var role: String { profile ?? (lead ? "lead" : "task") }
  var state: String {
    running ? "Working" : closed ? "Done" : status == "failed" ? "Failed" : "Idle"
  }
  var display: String {
    titleText
      ?? (lead
        ? (name.hasSuffix(".lead")
          ? project.capitalized : name.replacingOccurrences(of: ".", with: " ")) : title)
  }

  var title: String {
    let prefix = project + "."
    let short =
      name.lowercased().hasPrefix(prefix.lowercased()) ? String(name.dropFirst(prefix.count)) : name
    return short == "lead" ? "Lead" : short.replacingOccurrences(of: "-", with: " ").capitalized
  }
}

struct Session: Codable, Hashable {
  let host: Host
  let store: String
  let agent: Agent
}

enum Page: Codable, Hashable {
  case picker, projects
  case chat(Session)
  case tasks(Session)
  case sky, commons
  var title: String {
    switch self {
    case .picker: "New"
    case .projects: "Projects"
    case .chat(let s): s.agent.display
    case .tasks: "Tasks"
    case .sky: "Sky"
    case .commons: "Commons"
    }
  }
}

struct Pane: Identifiable, Codable {
  var id = UUID()
  var page: Page
  var weight = 1.0
  var minimized = false
}

struct Workspace: Identifiable, Codable {
  var id = UUID()
  var panes: [Pane]
  var focus: UUID
  var pinned = false
  var name = ""
  var isLauncher: Bool {
    !pinned && name.isEmpty && panes.count == 1 && panes[0].page == .picker
  }
  var title: String {
    if !name.isEmpty { return name }
    return panes.first(where: { $0.page != .picker })?.page.title
      ?? (panes.count > 1 ? "Agents" : "New")
  }
  var visible: [Pane] { panes.filter { !$0.minimized } }
  var tray: [Pane] { panes.filter(\.minimized) }

  init(_ pages: [Page], name: String = "", pinned: Bool = false) {
    self.name = name
    self.pinned = pinned
    panes = pages.map { Pane(page: $0) }
    focus = panes[0].id
  }

  mutating func reveal(_ page: Page) {
    if let pane = panes.first(where: { $0.page == page }) { restore(pane.id) } else { add(page) }
  }

  mutating func add(_ page: Page) {
    let pane = Pane(page: page)
    panes.append(pane)
    focus = pane.id
  }

  mutating func minimize(_ id: UUID) {
    guard visible.count > 1, let i = panes.firstIndex(where: { $0.id == id }) else { return }
    panes[i].minimized = true
    if focus == id { focus = panes.dropFirst(i).first { !$0.minimized }?.id ?? visible.last!.id }
  }

  mutating func restore(_ id: UUID) {
    guard let i = panes.firstIndex(where: { $0.id == id }) else { return }
    panes[i].minimized = false
    focus = id
  }

  mutating func close(_ id: UUID) {
    guard panes.count > 1 else { return }
    minimize(id)
    panes.removeAll { $0.id == id }
    if visible.isEmpty { restore(panes[0].id) }
  }

  mutating func move(_ id: UUID, to index: Int) {
    let slots = panes.indices.filter { !panes[$0].minimized }
    guard let source = visible.firstIndex(where: { $0.id == id }), slots.indices.contains(index)
    else { return }
    var row = visible
    row.insert(row.remove(at: source), at: index)
    for (slot, pane) in zip(slots, row) { panes[slot] = pane }
    focus = id
  }

  static let gap = 5.0
  static let resizeTarget = 9.0
  static let minimum = 290.0
  var minimumWidth: Double { Double(visible.count) * (Self.minimum + Self.gap) - Self.gap }

  func widths(_ width: Double) -> [Double] {
    let row = visible
    let space = max(0, width - minimumWidth)
    let sum = row.reduce(0) { $0 + $1.weight }
    return row.map { Self.minimum + space * $0.weight / sum }
  }

  mutating func resize(_ id: UUID, by delta: Double, width: Double) {
    guard width > minimumWidth, let l = panes.firstIndex(where: { $0.id == id }),
      let r = panes.indices.first(where: { $0 > l && !panes[$0].minimized })
    else { return }
    let total = visible.reduce(0) { $0 + $1.weight }
    let change = delta * total / (width - minimumWidth)
    let d = min(panes[r].weight - 0.001, max(0.001 - panes[l].weight, change))
    panes[l].weight += d
    panes[r].weight -= d
  }
}

struct Layout: Codable {
  var tabs: [Workspace]
  var selection: UUID
  var sidebar = true
  var expanded = true
  var current: Workspace {
    get { tabs.first { $0.id == selection }! }
    set { if let index = tabs.firstIndex(where: { $0.id == selection }) { tabs[index] = newValue } }
  }
  mutating func visit(_ page: Page) {
    if let existing = ([current] + tabs).first(where: {
      $0.panes.contains(where: { $0.page == page })
    }) {
      selection = existing.id
      current.reveal(page)
    } else {
      newTab(page)
    }
  }
  var recents: [Workspace] { tabs.filter { !$0.pinned && !$0.isLauncher } }
  // Keep the selected start page if restoring a layout with several.
  // Named, pinned and split workspaces are never folded into it.
  mutating func mergeLaunchers() {
    let keep = current.isLauncher ? selection : tabs.first(where: \.isLauncher)?.id
    tabs.removeAll { $0.isLauncher && $0.id != keep }
  }
  mutating func newTab(_ page: Page = .picker) {
    if page == .picker, let existing = tabs.first(where: \.isLauncher) {
      selection = existing.id
      return
    }
    let next = Workspace([page])
    tabs.insert(next, at: 0)
    selection = next.id
  }
  mutating func closeTab(_ id: UUID) {
    guard let index = tabs.firstIndex(where: { $0.id == id }) else { return }
    tabs.remove(at: index)
    if tabs.isEmpty {
      newTab()
    } else if selection == id {
      selection = tabs[min(index, tabs.count - 1)].id
    }
  }
  var valid: Bool {
    tabs.contains { $0.id == selection }
      && tabs.allSatisfy { tab in
        tab.visible.contains { $0.id == tab.focus } && tab.panes.allSatisfy { $0.weight > 0 }
      }
  }
}

extension Session {
  static func == (a: Session, b: Session) -> Bool {
    a.host == b.host && a.store == b.store && a.agent.id == b.agent.id
      && a.agent.name == b.agent.name
  }
  func hash(into hash: inout Hasher) {
    hash.combine(host)
    hash.combine(store)
    hash.combine(agent.id)
    hash.combine(agent.name)
  }
}
