import Foundation

enum Demo {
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
      host: .sample, store: "sample",
      agent: Agent(
        name: "\(name.lowercased()).\(role)", id: Int64(project * 10 + task), project: name,
        lead: task == 0, model: "Offline", running: task == 3, closed: task == 1,
        questions: project == 0 && task == 0 ? 1 : nil,
        working: project == 0 && task == 0 ? 1 : nil,
        profile: task == 0 ? ["superlead", "lead", "lead", "superfan", "lead"][project] : "task",
        folder: project == 0 ? "/Atlas" : "/Atlas/" + name,
        owner: task == 0 ? nil : name.lowercased() + ".lead",
        parent: task == 0 ? nil : Int64(project * 10)))
  }
  static var leads: [Session] { projects.indices.map { session($0) } }
  static func children(_ s: Session) -> [Session] {
    let p = Int(s.agent.id / 10)
    return tasks[p].indices.map { session(p, $0 + 1) }
  }

  static var layout: Layout {
    var first = Workspace([.chat(session(0)), .picker, .projects], name: "Atlas", pinned: true)
    first.focus = first.panes[1].id
    var tabs = [first] + leads.dropFirst().map { Workspace([.chat($0)], pinned: true) }
    tabs += [session(0, 2), session(1, 1), session(2, 1)].map { Workspace([.chat($0)]) }
    return Layout(tabs: tabs, selection: first.id)
  }

  static func history(_ session: Session) -> [Line] {
    guard session.agent.id == 0 else {
      return [
        Line(
          "assistant",
          "This is a sample conversation for \(session.agent.name). Messages stay in this demo until you quit."
        )
      ]
    }
    return [
      Line("user", "Can we take the trail map offline for Saturday’s field test?"),
      Line(
        "assistant",
        "Yes. I split the work into map tiles, route previews, and an offline cache. The first two are ready to try."
      ),
      Line("tool", "Checked 24 trail segments"),
      Line("tool", "Built the route preview"),
      Line(
        "assistant",
        "The full park takes 186 MB. A smaller download around the selected route would fit in 32 MB."
      ),
      Line("user", "Let’s start with the route. How much room does that give us on either side?"),
      Line(
        "assistant",
        "Two miles in each direction. That covers both trailheads and the detour past the lake.\n\nI’ll keep the overview map available beyond that boundary so you can still find your way back."
      ),
    ]
  }
}
