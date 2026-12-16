import SwiftUI

// Sonny's primary leads nest by nearest enclosing folder. A named extra
// lead is independent, even when its folder is inside another project.
struct ProjectLine: Identifiable {
  let session: Session
  let depth: Int
  var id: Session { session }

  static func rows(_ leads: [Session]) -> [ProjectLine] {
    let sorted = leads.sorted {
      ($0.agent.role == "superlead" ? 0 : 1, $0.agent.display.lowercased(), $0.agent.name) < (
        $1.agent.role == "superlead" ? 0 : 1, $1.agent.display.lowercased(), $1.agent.name
      )
    }
    let primary = sorted.filter { $0.agent.name.hasSuffix(".lead") }
    var folders: [String: Session] = [:]
    for lead in primary {
      if let folder = lead.agent.folder { folders[folder] = lead }
    }
    var children: [Session?: [Session]] = [:]
    for lead in primary {
      var parent: Session?
      if let folder = lead.agent.folder {
        var path = folder[...]
        while let slash = path.lastIndex(of: "/") {
          let dir = path[...slash]
          if dir.count < path.count, let candidate = folders[String(dir)] {
            parent = candidate
            break
          }
          path = path[..<slash]
          if let candidate = folders[String(path)] {
            parent = candidate
            break
          }
        }
      }
      children[parent, default: []].append(lead)
    }
    var stack = (children[nil] ?? []).reversed().map { ProjectLine(session: $0, depth: 0) }
    var result: [ProjectLine] = []
    while let row = stack.popLast() {
      result.append(row)
      stack += (children[row.session] ?? []).reversed().map {
        ProjectLine(session: $0, depth: row.depth + 1)
      }
    }
    return result
      + sorted.filter { !$0.agent.name.hasSuffix(".lead") }.map {
        ProjectLine(session: $0, depth: 0)
      }
  }
}
