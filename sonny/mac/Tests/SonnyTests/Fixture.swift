import Foundation

@testable import Sonny

/// Made-up projects for the tests: the app itself shows only real hosts.
enum Fixture {
  static let projects = ["Atlas", "Beacon", "Orchard", "Relay", "Tide"]
  static let tasks = [
    ["Map tiles", "Route preview", "Offline cache"], ["Signal review", "Event log"],
    ["Seed catalog", "Harvest dates"], ["Retry policy"], ["Forecast charts"],
  ]
  static func session(_ project: Int, _ task: Int = 0) -> Session {
    let name = projects[project]
    let role =
      task == 0
      ? "lead" : tasks[project][task - 1].lowercased().replacingOccurrences(of: " ", with: "-")
    return Session(
      host: .local, store: "fixture",
      agent: Agent(
        name: "\(name.lowercased()).\(role)", id: Int64(project * 10 + task), project: name,
        lead: task == 0, model: "fixture", running: task == 3, closed: task == 1,
        questions: project == 0 && task == 0 ? 1 : nil,
        working: project == 0 && task == 0 ? 1 : nil,
        profile: task == 0 ? ["superlead", "lead", "lead", "superfan", "lead"][project] : "task",
        folder: project == 0 ? "/Atlas" : "/Atlas/" + name,
        owner: task == 0 ? nil : name.lowercased() + ".lead",
        parent: task == 0 ? nil : Int64(project * 10)))
  }
  static var leads: [Session] { projects.indices.map { session($0) } }

  static var layout: Layout {
    var first = Workspace([.chat(session(0)), .picker, .projects], name: "Atlas", pinned: true)
    first.focus = first.panes[1].id
    var tabs = [first] + leads.dropFirst().map { Workspace([.chat($0)], pinned: true) }
    tabs += [session(0, 2), session(1, 1), session(2, 1)].map { Workspace([.chat($0)]) }
    return Layout(tabs: tabs, selection: first.id)
  }
}
