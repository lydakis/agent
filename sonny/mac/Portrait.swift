// Draw the same pixel portrait as Sonny's TUI welcome, including its palette.
import AppKit

let source = try String(contentsOfFile: "../src/banner.rs", encoding: .utf8)
let art = source.components(separatedBy: "const PORTRAIT:")[1].components(separatedBy: "];")[0]
let rows = art.matches(of: /\"([.a-zA-Z0-9]+)\"/).map { Array($0.1) }
let colors = source.components(separatedBy: "const PORTRAIT_COLORS:")[1]
  .matches(of: /\((\d+), (\d+), (\d+)\)/).map { m in
    NSColor(
      srgbRed: Double(m.1)! / 255, green: Double(m.2)! / 255, blue: Double(m.3)! / 255, alpha: 1)
  }
let palette = Dictionary(
  uniqueKeysWithValues: zip(
    "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ", colors))
let output = URL(filePath: CommandLine.arguments[1])
let icons = output.appending(path: "Sonny.iconset")
try FileManager.default.createDirectory(at: icons, withIntermediateDirectories: true)

func draw(_ size: Int, _ path: URL, icon: Bool) throws {
  let bitmap = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8,
    samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0,
    bitsPerPixel: 0)!
  NSGraphicsContext.saveGraphicsState()
  defer { NSGraphicsContext.restoreGraphicsState() }
  NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: bitmap)
  let scale = Double(size) / 40
  if icon {
    let rect = NSRect(x: 4 * scale, y: 4 * scale, width: 32 * scale, height: 32 * scale)
    let tile = NSBezierPath(roundedRect: rect, xRadius: 7 * scale, yRadius: 7 * scale)
    NSGradient(
      starting: NSColor(red: 0.10, green: 0.16, blue: 0.21, alpha: 1),
      ending: NSColor(red: 0.27, green: 0.39, blue: 0.46, alpha: 1))!.draw(in: tile, angle: 90)
    tile.addClip()
  }
  let unit = icon ? scale * 0.95 : scale
  for (y, row) in rows.enumerated() {
    for (x, key) in row.enumerated() {
      guard let color = palette[key] else { continue }
      color.setFill()
      let left = (20 * scale + Double(x - 15) * unit).rounded()
      let top = ((icon ? 34 : 39) * scale - Double(y) * unit).rounded()
      let right = (20 * scale + Double(x - 14) * unit).rounded()
      let bottom = ((icon ? 34 : 39) * scale - Double(y + 1) * unit).rounded()
      NSRect(x: left, y: bottom, width: right - left, height: top - bottom).fill()
    }
  }
  try bitmap.representation(using: .png, properties: [:])!.write(to: path)
}
try draw(200, output.appending(path: "Portrait.png"), icon: false)
for n in [16, 32, 128, 256, 512] {
  for scale in 1...2 {
    let file = "icon_\(n)x\(n)" + (scale == 2 ? "@2x" : "") + ".png"
    try draw(n * scale, icons.appending(path: file), icon: true)
  }
}
