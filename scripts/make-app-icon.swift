#!/usr/bin/env swift
// Renders the app icon: 又 ("mata", again) in Hiragino Mincho on an indigo gradient.
// The App Store rejects icons with alpha, so the bitmap is opaque RGB.
// Usage: scripts/make-app-icon.swift [output.png]

import AppKit
import CoreText

let side = 1024
let out = CommandLine.arguments.dropFirst().first
    ?? "apple/MataIOS/Sources/Assets.xcassets/AppIcon.appiconset/AppIcon.png"

let space = CGColorSpace(name: CGColorSpace.sRGB)!
guard let ctx = CGContext(
    data: nil, width: side, height: side, bitsPerComponent: 8, bytesPerRow: 0,
    space: space, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
else { fatalError("make-app-icon: cannot create bitmap context") }

func rgb(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat) -> CGColor {
    CGColor(colorSpace: space, components: [r / 255, g / 255, b / 255, 1])!
}

let size = CGFloat(side)
let background = CGGradient(
    colorsSpace: space,
    colors: [rgb(62, 66, 140), rgb(38, 40, 92), rgb(20, 21, 48)] as CFArray,
    locations: [0, 0.55, 1])!
ctx.drawLinearGradient(
    background, start: CGPoint(x: 0, y: 0), end: CGPoint(x: size, y: size), options: [])

let glow = CGGradient(
    colorsSpace: space,
    colors: [rgb(128, 132, 214).copy(alpha: 0.45)!, rgb(128, 132, 214).copy(alpha: 0)!] as CFArray,
    locations: [0, 1])!
ctx.drawRadialGradient(
    glow, startCenter: CGPoint(x: size * 0.5, y: size * 0.5), startRadius: 0,
    endCenter: CGPoint(x: size * 0.5, y: size * 0.5), endRadius: size * 0.45, options: [])

let fontName = "HiraMinProN-W6" as CFString
let font = CTFontCreateWithName(fontName, size * 0.62, nil)
guard (CTFontCopyPostScriptName(font) as String) == fontName as String
else { fatalError("make-app-icon: \(fontName) is not installed") }

let glyphText = NSAttributedString(string: "又", attributes: [
    NSAttributedString.Key(kCTFontAttributeName as String): font,
    NSAttributedString.Key(kCTForegroundColorAttributeName as String): rgb(246, 241, 226),
])
let line = CTLineCreateWithAttributedString(glyphText)
// Center the ink, not the em box: Mincho glyphs sit off-center within their advance.
let ink = CTLineGetBoundsWithOptions(line, .useGlyphPathBounds)
ctx.textPosition = CGPoint(x: (size - ink.width) / 2 - ink.minX, y: (size - ink.height) / 2 - ink.minY)
ctx.setShadow(offset: CGSize(width: 0, height: -size * 0.012), blur: size * 0.03,
              color: rgb(8, 8, 24).copy(alpha: 0.6))
CTLineDraw(line, ctx)

let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
guard let png = rep.representation(using: .png, properties: [:])
else { fatalError("make-app-icon: PNG encoding failed") }
try png.write(to: URL(fileURLWithPath: out))
