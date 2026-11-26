// Renders the placeholder app icon: `swift apple/MataIOS/scripts/make-app-icon.swift <out.png>`.
// Placeholder until real artwork exists. The App Store rejects icons with an alpha
// channel, so the bitmap is opaque RGB.
import AppKit
import CoreGraphics

let size = 1024
let out = URL(fileURLWithPath: CommandLine.arguments.dropFirst().first ?? "AppIcon.png")

guard let ctx = CGContext(
    data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0,
    space: CGColorSpace(name: CGColorSpace.sRGB)!,
    bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
) else { fatalError("no bitmap context") }

// Calm indigo-to-ink diagonal gradient, matching MataUI's dark theme.
let colors = [
    CGColor(srgbRed: 0.24, green: 0.26, blue: 0.55, alpha: 1),
    CGColor(srgbRed: 0.09, green: 0.10, blue: 0.20, alpha: 1),
] as CFArray
let gradient = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB), colors: colors, locations: [0, 1])!
ctx.drawLinearGradient(gradient, start: .zero, end: CGPoint(x: size, y: size), options: [])

// 「マ」 — the first kana of the name, set in the system's Japanese font.
NSGraphicsContext.current = NSGraphicsContext(cgContext: ctx, flipped: false)
let font = NSFont(name: "HiraginoSans-W6", size: 640) ?? .systemFont(ofSize: 640, weight: .semibold)
let glyph = NSAttributedString(string: "マ", attributes: [
    .font: font,
    .foregroundColor: NSColor(srgbRed: 0.96, green: 0.95, blue: 0.90, alpha: 1),
])
// Center on the inked glyph bounds, not the font's line box (which includes ascent/descent).
let line = CTLineCreateWithAttributedString(glyph)
let ink = CTLineGetImageBounds(line, ctx)
ctx.textPosition = CGPoint(x: (CGFloat(size) - ink.width) / 2 - ink.minX,
                           y: (CGFloat(size) - ink.height) / 2 - ink.minY)
CTLineDraw(line, ctx)
NSGraphicsContext.current = nil

guard let image = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(out as CFURL, "public.png" as CFString, 1, nil)
else { fatalError("cannot create PNG") }
CGImageDestinationAddImage(dest, image, nil)
guard CGImageDestinationFinalize(dest) else { fatalError("cannot write \(out.path)") }
