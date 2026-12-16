import SwiftUI

struct Stage: View {
  @Environment(Desk.self) var desk
  @Namespace var space
  @FocusState private var focus: UUID?
  @State private var restoredFocus = false
  let tab: Workspace
  @State var dragging: UUID?
  @State var shift = 0.0
  @State var resizing = 0.0
  @State var hovered: UUID?
  @State var titles = false
  private struct FocusTarget: Equatable {
    let id: UUID
    let page: Page
  }
  var split: Bool { tab.panes.count > 1 }
  var body: some View {
    VStack(spacing: 0) {
      if split { toolbar.frame(height: 50) }
      HStack(spacing: 5) {
        GeometryReader { proxy in
          let width = max(proxy.size.width, tab.minimumWidth)
          let sizes = tab.widths(width)
          ScrollViewReader { scroll in
            ScrollView(.horizontal) {
              HStack(spacing: 0) {
                ForEach(Array(tab.visible.enumerated()), id: \.element.id) { i, pane in
                  panel(pane, width: sizes[i], sizes: sizes)
                    .frame(width: sizes[i], height: proxy.size.height)
                    .matchedGeometryEffect(id: pane.id, in: space)
                    .offset(x: dragging == pane.id ? shift : 0)
                    .zIndex(dragging == pane.id ? 2 : 0)
                    .id(pane.id)
                    .transition(
                      desk.reduce ? .identity : .opacity.combined(with: .scale(scale: 0.96))
                    )
                    .overlay(alignment: .trailing) {
                      if i < sizes.count - 1 {
                        divider(pane, width: width).offset(
                          x: (Workspace.gap + Workspace.resizeTarget) / 2)
                      }
                    }
                    .padding(.trailing, i == sizes.count - 1 ? 0 : Workspace.gap)
                }
              }
            }.scrollBounceBehavior(.basedOnSize, axes: .horizontal)
              .onChange(of: tab.focus, initial: true) {
                if width > proxy.size.width {
                  withAnimation(desk.motion) { scroll.scrollTo(tab.focus, anchor: .center) }
                }
              }
          }
        }
        if let session = desk.marginSession {
          Margin(c: desk.conversation(session)).frame(width: 238).clipShape(.rect(cornerRadius: 11))
            .overlay(
              RoundedRectangle(cornerRadius: 11).strokeBorder(.white.opacity(0.15), lineWidth: 0.5)
            )
            .transition(desk.reduce ? .identity : .move(edge: .trailing).combined(with: .opacity))
        }
      }.padding(.top, split ? 0 : 5)
    }.overlay(alignment: .topTrailing) {
      if !split {
        addButton.padding(.top, 11).padding(.trailing, desk.marginSession == nil ? 6 : 249)
      }
    }
    .task(
      id: tab.visible.first(where: { $0.id == tab.focus }).map {
        FocusTarget(id: $0.id, page: $0.page)
      }
    ) {
      // End the old field editor before focusing a field in an
      // inserted pane. Otherwise the launcher can keep keyboard input.
      if focus != tab.focus {
        restoredFocus = false
        focus = nil
        desk.paneBounds.object(forKey: tab.focus as NSUUID)?.window?.makeFirstResponder(nil)
      }
      await Task.yield()
      guard !Task.isCancelled else { return }
      guard let pane = tab.visible.first(where: { $0.id == tab.focus }) else { return }
      restoredFocus = true
      switch pane.page {
      case .chat, .projects, .picker: focus = tab.focus
      default:
        focus = nil
        desk.paneBounds.object(forKey: tab.focus as NSUUID)?.window?.makeFirstResponder(nil)
      }
    }
    .onChange(of: focus) { if restoredFocus, let focus { desk.focus(focus) } }
  }

  func restore(_ pane: Pane) {
    restoredFocus = false
    focus = nil
    desk.paneBounds.object(forKey: tab.focus as NSUUID)?.window?.makeFirstResponder(nil)
    withAnimation(desk.motion, completionCriteria: .logicallyComplete) {
      desk.layout.current.restore(pane.id)
    } completion: {
      guard desk.layout.selection == tab.id, desk.layout.current.focus == pane.id else { return }
      switch pane.page {
      case .chat, .picker, .projects:
        focus = pane.id
      default: break
      }
      restoredFocus = true
    }
    desk.thumbnails[pane.id] = nil
    desk.save()
  }

  var toolbar: some View {
    HStack(spacing: 9) {
      Button {
        titles.toggle()
      } label: {
        HStack(spacing: 13) {
          Text(tab.title).lineLimit(1)
          StackIcon(tab: tab)
        }
        .font(.system(size: 13, weight: .medium)).padding(.horizontal, 12).frame(height: 30)
        .overlay(Capsule().strokeBorder(.white.opacity(0.14)))
      }.buttonStyle(Hover(radius: 16)).popover(isPresented: $titles) {
        VStack(alignment: .leading) {
          ForEach(tab.panes) { pane in
            Button {
              titles = false
              restore(pane)
            } label: {
              HStack {
                pane.page.icon
                Text(pane.page.title)
                Spacer()
                if pane.minimized { Image(systemName: "minus") }
              }.padding(8)
            }
          }
          Divider()
          Button("Rename…") {
            titles = false
            desk.dialogs = .rename
          }.padding(8)
        }.frame(width: 215).padding(8)
      }
      Spacer(minLength: 4).contentShape(.rect).gesture(WindowDragGesture())
      if !tab.tray.isEmpty {
        HStack(spacing: 16) {
          ForEach(tab.tray) { p in
            Button {
              restore(p)
            } label: {
              RoundedRectangle(cornerRadius: 6).fill(Color(hex: 0x364953))
                .overlay {
                  if let image = desk.thumbnails[p.id] {
                    Image(nsImage: image).resizable().interpolation(.high).scaledToFill()
                  } else {
                    Thumbnail(page: p.page)
                  }
                }.clipShape(.rect(cornerRadius: 6))
                .overlay(
                  RoundedRectangle(cornerRadius: 6).strokeBorder(
                    .white.opacity(0.22), lineWidth: 0.6)
                )
                .frame(width: max(28, min(64, 320 / Double(tab.tray.count))), height: 28)
                .matchedGeometryEffect(id: p.id, in: space)
            }.buttonStyle(Hover(radius: 6, zoom: true))
              .overlay(alignment: .topLeading) {
                p.page.icon.font(.system(size: 9)).frame(width: 15, height: 15).background(
                  Color.surface, in: .rect(cornerRadius: 4)
                ).offset(x: -5, y: -4).allowsHitTesting(false)
              }
              .help("Restore " + p.page.title).accessibilityLabel("Restore " + p.page.title)
          }
        }.offset(y: 1).padding(.horizontal, 5)
        Rectangle().fill(.white.opacity(0.2)).frame(width: 0.5, height: 18).padding(.trailing, 5)
      }
      addButton
    }.padding(.leading, desk.layout.sidebar ? 9 : 120).padding(.trailing, 6)
  }
  var addButton: some View {
    @Bindable var desk = desk
    return Button {
      desk.add.toggle()
    } label: {
      HStack(spacing: 7) {
        Image(systemName: "plus")
        Text("Add")
      }.font(.system(size: 12.5, weight: .semibold))
        .frame(width: 68, height: 29).foregroundStyle(.white)
    }.buttonStyle(Hover(radius: 15, fill: .sea, zoom: true))
      .popover(isPresented: $desk.add, arrowEdge: .bottom) {
        AddMenu().environment(desk)
      }
  }
  func panel(_ p: Pane, width: Double, sizes: [Double]) -> some View {
    let active = tab.focus == p.id || hovered == p.id
    return VStack(spacing: 0) {
      HStack(spacing: 6) {
        if split {
          grip(p, sizes: sizes)
        }
        p.page.icon
        Text(p.page.title).fontWeight(.medium).lineLimit(1).contextMenu {
          if case .chat(let s) = p.page { PinAction(s: s) }
        }
        Spacer(minLength: 0)
        if case .chat(let s) = p.page {
          if s.agent.lead {
            Icon("checklist", "Open tasks alongside") { desk.show(.tasks(s)) }
          } else if let lead = desk.parent(s) {
            Icon("arrow.turn.up.left", "Open lead alongside") { desk.visit(lead, beside: true) }
          }
          Icon("sidebar.right", "Conversation margin") {
            desk.focus(p.id)
            withAnimation(desk.motion) { desk.margin = tab.focus != p.id || !desk.margin }
          }
        }
        if split {
          if sizes.count > 1 {
            Icon("minus", "Minimize " + p.page.title) { desk.minimize(p.id) }
          }
          Icon("xmark", "Close " + p.page.title) { desk.close(p.id) }
        }
      }.padding(.leading, split ? 7 : desk.layout.sidebar ? 16 : 122).padding(
        .trailing, split ? 7 : 84
      )
      .frame(height: 41).background(.white.opacity(0.001))
      .opacity(active ? 1 : 0.42).animation(
        desk.reduce ? nil : .easeOut(duration: 0.14), value: active
      )
      .onHover { over in hovered = over ? p.id : nil }
      Rectangle().fill(.white.opacity(0.105)).frame(height: 0.5)
      Group {
        switch p.page {
        case .picker: AgentPicker(id: p.id, focus: $focus)
        case .projects: Projects(id: p.id, focus: $focus)
        case .chat(let s): Chat(c: desk.conversation(s), id: p.id, focus: $focus)
        case .tasks(let s): Tasks(lead: s)
        case .sky, .commons:
          if let host = desk.hosts.last {
            if p.page == .sky { Sky(host: host) } else { Commons(host: host) }
          } else {
            Button("Connect to Sonny…") { desk.dialogs = .hosts }
          }
        }
      }.frame(maxWidth: .infinity, maxHeight: .infinity)
    }.background(
      LinearGradient(
        colors: [Color(hex: 0x33444f), Color(hex: 0x3a4e59)], startPoint: .top, endPoint: .bottom)
    )
    .background(PaneBounds(id: p.id, desk: desk))
    .clipShape(.rect(cornerRadius: 11))
    .overlay(
      RoundedRectangle(cornerRadius: 11).strokeBorder(.white.opacity(0.18), lineWidth: 0.5)
        .allowsHitTesting(false)
    )
    .contentShape(.rect)
    .simultaneousGesture(TapGesture().onEnded { desk.focus(p.id) })
    .scaleEffect(dragging == p.id && !desk.reduce ? 0.97 : 1)
    .shadow(color: .black.opacity(dragging == p.id ? 0.32 : 0), radius: 15, y: 6)
    .shadow(color: .black.opacity(0.13), radius: 1.5, y: 1)
  }
  func grip(_ p: Pane, sizes: [Double]) -> some View {
    VStack(spacing: 2.5) {
      ForEach(0..<2) { _ in
        HStack(spacing: 2.5) {
          Circle().frame(width: 2.4)
          Circle().frame(width: 2.4)
        }
      }
    }.frame(width: 28, height: 28).contentShape(.rect)
      .help("Drag to reorder").accessibilityLabel("Move " + p.page.title)
      .gesture(
        DragGesture(minimumDistance: 3, coordinateSpace: .global).onChanged { v in
          dragging = p.id
          shift = v.translation.width
        }.onEnded { v in
          guard let i = tab.visible.firstIndex(where: { $0.id == p.id }) else { return }
          let x =
            sizes.prefix(i).reduce(0, +) + Double(i) * Workspace.gap + sizes[i] / 2
            + v.translation.width
          var slot = 0
          var edge = sizes[0]
          while x > edge && slot + 1 < sizes.count {
            slot += 1
            edge += sizes[slot] + Workspace.gap
          }
          desk.edit {
            $0.current.move(p.id, to: slot)
            dragging = nil
            shift = 0
          }
        }
      )
      .contextMenu {
        Button("Move Left") { move(p, -1) }
        Button("Move Right") { move(p, 1) }
      }
  }
  func move(_ p: Pane, _ step: Int) {
    if let i = tab.visible.firstIndex(where: { $0.id == p.id }) {
      desk.edit { $0.current.move(p.id, to: i + step) }
    }
  }
  func divider(_ p: Pane, width: Double) -> some View {
    Rectangle().fill(.white.opacity(0.001)).frame(width: Workspace.resizeTarget)
      .onHover { if $0 { NSCursor.resizeLeftRight.push() } else { NSCursor.pop() } }
      .gesture(
        DragGesture(minimumDistance: 0, coordinateSpace: .global).onChanged { v in
          desk.layout.current.resize(p.id, by: v.translation.width - resizing, width: width)
          resizing = v.translation.width
        }.onEnded { _ in
          resizing = 0
          desk.save()
        })
  }
}

struct Thumbnail: View {
  let page: Page
  var body: some View {
    Canvas { ctx, size in
      if page == .picker {
        ctx.fill(
          Path(
            roundedRect: CGRect(x: 8, y: 10, width: size.width - 16, height: 8), cornerRadius: 2),
          with: .color(.black.opacity(0.24)))
      } else {
        for i in 0..<5 {
          let length = (size.width - 14) * [0.58, 0.94, 0.72, 0.88, 0.44][i]
          ctx.fill(
            Path(CGRect(x: 9, y: Double(6 + i * 4), width: length, height: 1)),
            with: .color(.white.opacity(0.24)))
        }
      }
    }
  }
}
