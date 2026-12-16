import Foundation
import Testing

@testable import Sonny

@Test func trayKeepsSlotAndSizes() throws {
  var w = Workspace([.chat(Demo.session(0)), .picker, .projects])
  let ids = w.panes.map(\.id)
  w.resize(ids[0], by: 60, width: 1210)
  #expect(w.widths(1210) == [460, 340, 400])
  w.minimize(ids[1])
  #expect(w.visible.map(\.id) == [ids[0], ids[2]])
  let data = try JSONEncoder().encode(w)
  w = try JSONDecoder().decode(Workspace.self, from: data)
  w.restore(ids[1])
  #expect(w.visible.map(\.id) == ids)
  #expect(w.widths(1210) == [460, 340, 400])
  #expect(w.focus == ids[1])
}

@Test func lastVisibleAlwaysHasFocus() {
  var w = Workspace([.chat(Demo.session(0)), .picker, .projects])
  let ids = w.panes.map(\.id)
  w.move(ids[0], to: 2)
  #expect(w.visible.map(\.id) == [ids[1], ids[2], ids[0]])
  w.minimize(ids[0])
  w.minimize(ids[1])
  w.minimize(ids[2])
  #expect(w.visible.count == 1)
  w.close(ids[2])
  #expect(w.visible.count == 1)
  #expect(w.visible.first?.id == w.focus)
}

@MainActor @Test func marginFollowsConversationAcrossDuplicatesAndTray() {
  let desk = Desk()
  let a = Demo.session(0)
  let b = Demo.session(1)
  var w = Workspace([.chat(a), .chat(b), .chat(a), .projects])
  desk.layout = Layout(tabs: [w], selection: w.id)
  desk.margin = true
  let shared = desk.conversation(a)
  #expect(shared.details?.notes.count == 2)
  for i in [1, 3, 2] {
    w.focus = w.panes[i].id
    desk.layout.current = w
    if i == 3 {
      #expect(desk.marginSession == nil)
    } else if let session = desk.marginSession {
      #expect((desk.conversation(session) === shared) == (i == 2))
    } else {
      Issue.record("Missing margin")
    }
  }
  let id = w.focus
  w.move(id, to: 0)
  w.minimize(id)
  w.restore(id)
  desk.layout.current = w
  #expect(desk.marginSession == a)
  #expect(desk.conversation(a) === shared)
  let other = Session(host: .ssh("test"), store: a.store, agent: a.agent)
  #expect(desk.conversation(other) !== shared)
  #expect(desk.conversation(Session(host: a.host, store: "other", agent: a.agent)) !== shared)
}

@Test func aliases() {
  #expect(Bridge.validAlias("lab-mini"))
  #expect(!Bridge.validAlias("-oProxyCommand"))
  #expect(!Bridge.validAlias("a b"))
}

@Test func selectingPinnedTabReusesSavedWorkspace() throws {
  var layout = Demo.layout
  let original = layout.current
  let order = original.panes.map(\.id)
  layout = try JSONDecoder().decode(Layout.self, from: JSONEncoder().encode(layout))
  #expect(layout.current.id == original.id)
  #expect(layout.current.focus == original.focus)
  #expect(layout.current.panes.map(\.id) == order)
  layout.current.minimize(order[1])
  layout.visit(.chat(Demo.session(1)))
  #expect(layout.current.panes.count == 1)
  layout.visit(.chat(Demo.session(0)))
  #expect(layout.tabs.count == Demo.layout.tabs.count)
  #expect(layout.current.tray.first?.id == order[1])
  #expect(layout.current.focus == order[0])
  #expect(layout.current.panes.map(\.id) == order)
}

@Test func projectHierarchyMatchesFolderBoundaries() {
  let atlas = Demo.session(0)
  let beacon = Demo.session(1)
  let other = Session(
    host: .sample, store: "sample",
    agent: Agent(
      name: "atlas.lead.ops", id: 120, project: "atlas", lead: true, model: nil, folder: "/Atlas"))
  let sibling = Session(
    host: .sample, store: "sample",
    agent: Agent(
      name: "atlas2.lead", id: 121, project: "atlas2", lead: true, model: nil, folder: "/Atlas2"))
  let leads = [sibling, atlas, beacon, other]
  let shown = ProjectLine.rows(leads)
  #expect(shown.map(\.session) == [atlas, beacon, sibling, other])
  #expect(shown.map(\.depth) == [0, 1, 0, 0])
  #expect(ProjectLine.rows([sibling]).map(\.session) == [sibling])
}

@Test func inlineTaskPagesBoundDrawingAndReachLastMatch() {
  var list = Demo.children(Demo.session(0))
  #expect(list.count == 3)
  for n in 4...500 {
    let agent = Agent(
      name: "atlas.trail-survey-\(n)", id: Int64(n + 1000), project: "Atlas", lead: false,
      model: "Offline", closed: true, owner: "atlas.lead", parent: 0)
    list.append(Session(host: .sample, store: "sample", agent: agent))
  }
  let pages = stride(from: 0, to: list.count, by: 5).map {
    TaskPage(list, query: "", offset: $0, limit: 5)
  }
  #expect(pages.count == 100)
  #expect(pages.allSatisfy { $0.rows.count == 5 })
  #expect(Set(pages.flatMap(\.rows)) == Set(list))
  let match = TaskPage(list, query: "survey 500", offset: 15, limit: 5)
  #expect(match.rows.first?.agent.name == "atlas.trail-survey-500")
}

@Test func newOpensLauncherAndProjectsIsSeparate() {
  var layout = Demo.layout
  let original = layout.selection
  layout.newTab()
  let newID = layout.selection
  #expect(layout.current.panes.map(\.page) == [.picker])
  layout.current.panes[0].page = .projects
  #expect(layout.current.panes.map(\.page) == [.projects])
  #expect(layout.selection == newID)
  layout.closeTab(newID)
  #expect(layout.selection == original)
  #expect(layout.current.panes.count == 3)
  layout.visit(.projects)
  #expect(layout.current.focus == layout.current.panes[2].id)
}

@Test func restoreDeduplicatesOnlyUnpinnedBlankLaunchers() throws {
  let empty = Workspace([.picker])
  let pinned = Workspace([.picker], pinned: true)
  let custom = Workspace([.picker], name: "Saved")
  let split = Workspace([.picker, .chat(Demo.session(0))])
  let tabs = [Workspace([.picker]), empty, Workspace([.picker]), pinned, custom, split]
  var layout = Layout(tabs: tabs, selection: empty.id)
  layout = try JSONDecoder().decode(Layout.self, from: JSONEncoder().encode(layout))
  layout.mergeLaunchers()
  #expect(layout.selection == empty.id)
  #expect(layout.tabs.map(\.id) == [empty.id, pinned.id, custom.id, split.id])
  #expect(layout.recents.map(\.id) == [custom.id, split.id])
  for _ in 0..<5 { layout.newTab() }
  #expect(layout.selection == empty.id)
  #expect(layout.tabs.count == 4)
  layout.current.panes[0].page = .chat(Demo.session(1))
  #expect(layout.recents.first?.title == "Beacon")
  layout.newTab()
  layout.newTab()
  #expect(layout.recents.count == 3)
  #expect(layout.tabs.filter(\.isLauncher).count == 1)
  layout.current.add(.projects)
  #expect(layout.recents.first?.title == "Projects")
  #expect(layout.current.panes.count == 2)
}

@Test func twoAndThreePaneWidthsIncludeOnlyInteriorGutters() {
  var w = Workspace([.picker, .projects, .sky])
  let middle = w.panes[1].id
  #expect(Workspace.gap == 5)
  #expect(w.minimumWidth == 880)
  #expect(w.widths(1210) == [400, 400, 400])
  w.minimize(middle)
  #expect(w.widths(1210) == [602.5, 602.5])
  w.resize(w.focus, by: 55, width: 1210)
  #expect(w.widths(1210) == [657.5, 547.5])
  w.restore(middle)
  #expect(abs(w.widths(1210).reduce(0, +) + 10 - 1210) < 0.001)
  #expect(w.widths(1210)[1] == 400)
}

@Test func trayOfTwoKeepsTheOtherTwoEqual() {
  var w = Workspace([.chat(Demo.session(0)), .picker, .projects, .sky])
  let original = w.panes.map(\.id)
  w.minimize(original[1])
  w.minimize(original[2])
  #expect(w.visible.map(\.id) == [original[0], original[3]])
  #expect(w.tray.map(\.id) == [original[1], original[2]])
  #expect(w.widths(1209) == [602, 602])
  w.restore(original[2])
  w.restore(original[1])
  #expect(w.visible.map(\.id) == original)
}

@MainActor @Test func launchOnlyShowsSyntheticDataWhenExplicitlyRequested() throws {
  let defaults = try #require(UserDefaults(suiteName: UUID().uuidString))
  let desk = Desk(defaults: defaults, demo: false)
  #expect(desk.hosts.isEmpty && desk.leads.isEmpty)
  #expect(desk.layout.current.isLauncher)
  let demo = Desk(defaults: defaults, demo: true)
  #expect(demo.hosts == [.sample])
  demo.save()
  #expect(defaults.data(forKey: "liveLayout") == nil)
}

@MainActor @Test func hostCommandIncludesHomebrewAndKeepalives() throws {
  let host = Host.ssh("sample-host")
  let process = try Bridge.process(host, config: nil)
  #expect(process.arguments?.last?.contains("/home/linuxbrew/.linuxbrew/bin") == true)
  #expect(process.arguments?.contains("-oServerAliveInterval=15") == true)
}
