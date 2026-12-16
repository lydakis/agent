import SwiftUI

struct Sidebar: View {
  @Environment(Desk.self) var desk
  var body: some View {
    VStack(spacing: 0) {
      ScrollView {
        VStack(alignment: .leading, spacing: 3) {
          LazyVGrid(
            columns: Array(repeating: GridItem(.flexible(), spacing: 6), count: 3), spacing: 6
          ) {
            ForEach(desk.layout.tabs.filter(\.pinned)) { tab in row(tab) }
          }.padding(.bottom, 9)
          Button {
            desk.edit { $0.expanded.toggle() }
          } label: {
            HStack {
              Text("Recents").fontWeight(.medium)
              Spacer()
              Image(systemName: desk.layout.expanded ? "chevron.down" : "chevron.right").font(
                .system(size: 9))
            }.padding(.horizontal, 9).frame(height: 29)
          }.foregroundStyle(Color.dim).padding(.top, 5)
          if desk.layout.expanded {
            Button {
              desk.start()
            } label: {
              HStack(spacing: 7) {
                Image(systemName: "plus").frame(width: 17)
                Text("New")
              }.frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 9).frame(
                height: 34)
            }.foregroundStyle(.white.opacity(desk.layout.current.isLauncher ? 0.95 : 0.58))
              .background(
                .white.opacity(desk.layout.current.isLauncher ? 0.12 : 0),
                in: .rect(cornerRadius: 9))
            ForEach(desk.layout.recents) { tab in row(tab) }
          }
        }.padding(.horizontal, 6)
      }
      HStack {
        Button {
          desk.dialogs = .hosts
        } label: {
          Label(
            desk.demo ? "Demo" : desk.hosts.isEmpty ? "Connect" : "Hosts",
            systemImage: "desktopcomputer"
          ).padding(7)
        }.help("Manage hosts")
        Spacer()
        Icon("magnifyingglass", "Find tab  ⌘K") { desk.dialogs = .find }
      }.foregroundStyle(Color.dim).padding(9)
    }.font(.system(size: 13, weight: .medium))
  }
  func row(_ tab: Workspace) -> some View {
    let selected = desk.layout.selection == tab.id
    return Button {
      desk.select(tab.id)
    } label: {
      HStack(spacing: 7) {
        if tab.panes.count > 1 {
          StackIcon(tab: tab).frame(width: 17)
        } else {
          tab.panes[0].page.icon.font(.system(size: tab.pinned ? 17 : 13)).frame(width: 17)
        }
        if !tab.pinned {
          Text(tab.title).lineLimit(1)
          Spacer(minLength: 0)
        }
      }.padding(.horizontal, 9).frame(maxWidth: .infinity).frame(height: tab.pinned ? 41 : 38)
        .overlay(
          RoundedRectangle(cornerRadius: 10).strokeBorder(
            .white.opacity(selected ? 0.4 : 0), lineWidth: 0.75))
    }.buttonStyle(
      Hover(
        radius: 10, fill: .white.opacity(selected ? 0.19 : tab.pinned ? 0.095 : 0), zoom: tab.pinned
      )
    )
    .help(tab.title + " · " + tab.panes.map(\.page.title).joined(separator: " / "))
    .accessibilityLabel(tab.title)
    .contextMenu {
      Button(tab.pinned ? "Unpin" : "Pin") {
        desk.select(tab.id)
        desk.edit { $0.current.pinned.toggle() }
      }
      Button("Rename…") {
        desk.select(tab.id)
        desk.dialogs = .rename
      }
      Button("Close Tab") { desk.edit { $0.closeTab(tab.id) } }
    }
  }
}
