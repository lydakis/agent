import SwiftUI

extension Color {
  init(hex n: Int) {
    self.init(
      .sRGB, red: Double(n >> 16) / 255, green: Double((n >> 8) & 255) / 255,
      blue: Double(n & 255) / 255)
  }
  static let ink = Color(hex: 0xe0e7eb)
  static let dim = Color(hex: 0x93a6b0)
  static let sea = Color(hex: 0x006e98)
  static let surface = Color(hex: 0x29333a)
}

struct Hover: ButtonStyle {
  var radius = 8.0
  var fill: Color = .clear
  var zoom = false
  func makeBody(configuration: Configuration) -> some View {
    Surface(label: configuration.label, pressed: configuration.isPressed, style: self)
  }
  struct Surface: View {
    var label: ButtonStyleConfiguration.Label
    var pressed: Bool
    var style: Hover
    @State private var over = false
    @Environment(\.accessibilityReduceMotion) private var reduce
    var body: some View {
      label.background(style.fill)
        .background(.white.opacity(pressed ? 0.17 : over ? 0.085 : 0))
        .clipShape(.rect(cornerRadius: style.radius))
        .contentShape(.rect)
        .scaleEffect(reduce ? 1 : pressed ? 0.96 : over && style.zoom ? 1.045 : 1)
        .animation(reduce ? nil : .smooth(duration: 0.13), value: over)
        .animation(reduce ? nil : .smooth(duration: 0.09), value: pressed)
        .onHover { over = $0 }
    }
  }
}

struct Icon: View {
  let symbol: String
  let help: String
  let action: () -> Void
  init(_ symbol: String, _ help: String, _ action: @escaping () -> Void) {
    self.symbol = symbol
    self.help = help
    self.action = action
  }
  var body: some View {
    Button(action: action) {
      Image(systemName: symbol).font(.system(size: 13, weight: .medium)).frame(
        width: 28, height: 28)
    }.buttonStyle(Hover()).help(help).accessibilityLabel(help)
  }
}

extension Page {
  var mark: (String, Color) {
    switch self {
    case .chat(let s):
      switch s.agent.project.lowercased() {
      case "atlas": ("mountain.2.fill", Color(hex: 0x7edeca))
      case "beacon": ("bolt.fill", Color(hex: 0xffad6e))
      case "orchard": ("leaf.fill", Color(hex: 0xaad982))
      case "relay": ("waveform", Color(hex: 0xc2a5fb))
      case "tide": ("water.waves", Color(hex: 0x79c1ff))
      default: (s.agent.lead ? "person.crop.circle.fill" : "circle.dotted", .mint)
      }
    case .picker: ("plus", .dim)
    case .projects: ("square.grid.2x2.fill", Color(hex: 0x87c7ef))
    case .tasks: ("checklist", .mint)
    case .sky: ("sparkles", .indigo)
    case .commons: ("bubble.left.and.bubble.right.fill", .orange)
    }
  }
  var icon: some View { Image(systemName: mark.0).foregroundStyle(mark.1) }
}

struct StackIcon: View {
  let tab: Workspace
  var body: some View {
    ZStack {
      ForEach(Array(tab.panes.prefix(3).enumerated().reversed()), id: \.element.id) { i, p in
        p.page.icon.font(.system(size: 11, weight: .bold)).frame(width: 17, height: 17)
          .background(Color(hex: 0x26343d), in: .rect(cornerRadius: 5))
          .overlay(RoundedRectangle(cornerRadius: 5).stroke(.white.opacity(0.13), lineWidth: 0.5))
          .rotationEffect(.degrees(Double(i) * 10 - 7)).offset(
            x: Double(i) * 4 - 3)
      }
    }.frame(width: 23)
  }
}

struct Dots: View {
  var body: some View {
    Canvas { ctx, size in
      var points = Path()
      for y in stride(from: 8.0, to: size.height, by: 16) {
        for x in stride(from: 8.0, to: size.width, by: 16) {
          points.addEllipse(in: CGRect(x: x, y: y, width: 1.4, height: 1.4))
        }
      }
      ctx.fill(points, with: .color(.white.opacity(0.085)))
    }.allowsHitTesting(false)
  }
}
