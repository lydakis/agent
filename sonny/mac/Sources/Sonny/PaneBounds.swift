import SwiftUI

// A geometry marker only. No display capture permissions are needed.
struct PaneBounds: NSViewRepresentable {
  let id: UUID
  let desk: Desk
  final class Marker: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
  }
  func makeNSView(context: Context) -> Marker { Marker() }
  func updateNSView(_ marker: Marker, context: Context) {
    desk.paneBounds.setObject(marker, forKey: id as NSUUID)
  }
}

extension Desk {
  func minimize(_ id: UUID) {
    guard layout.current.visible.count > 1 else { return }
    if let marker = paneBounds.object(forKey: id as NSUUID),
      let root = marker.window?.contentView
    {
      let rect = marker.convert(marker.bounds, to: root)
      if root.bounds.contains(rect), let bitmap = root.bitmapImageRepForCachingDisplay(in: rect) {
        root.cacheDisplay(in: rect, to: bitmap)
        if let pixels = bitmap.cgImage {
          let source = NSImage(cgImage: pixels, size: rect.size)
          // Preserve the actual pane aspect. The tray shows a crop near
          // the top, retaining only this small raster until restored.
          let thumbnail = NSImage(size: NSSize(width: 64, height: 28))
          thumbnail.lockFocus()
          let scale = max(64 / rect.width, 28 / rect.height)
          let size = NSSize(width: rect.width * scale, height: rect.height * scale)
          NSGraphicsContext.current?.imageInterpolation = .high
          source.draw(
            in: NSRect(
              x: (64 - size.width) / 2, y: 28 - size.height, width: size.width, height: size.height)
          )
          thumbnail.unlockFocus()
          thumbnails[id] = thumbnail
        }
      }
    }
    edit { $0.current.minimize(id) }
  }
}
