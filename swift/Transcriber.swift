// Live transcript with SpeechAnalyzer (macOS 26+), behind a C ABI for src/transcribe.rs.
// Rust feeds mono Float32 frames at the device rate; results come back through `cb`:
// kind 0 = volatile text (replaces the previous volatile), 1 = final text (append),
// 2 = status or error ("" clears it), 3 = done: `ctx` is never used again.

import AVFoundation
import Foundation
import Speech

public typealias Callback = @convention(c) (UnsafeMutableRawPointer?, Int32, UnsafePointer<CChar>) -> Void

final class Feed {
    let cont: AsyncStream<[Float]>.Continuation
    init(_ cont: AsyncStream<[Float]>.Continuation) { self.cont = cont }
}

/// nil when SpeechAnalyzer isn't available (macOS < 26).
@_cdecl("rt_start")
public func rt_start(_ rate: Double, _ lang: UnsafePointer<CChar>, _ ctx: UnsafeMutableRawPointer?, _ cb: Callback) -> UnsafeMutableRawPointer? {
    guard #available(macOS 26, *) else { return nil }
    let lang = String(cString: lang)
    let want = lang.isEmpty ? Locale.current : Locale(identifier: lang)
    let (samples, cont) = AsyncStream<[Float]>.makeStream()
    let ctxBits = UInt(bitPattern: ctx)
    Task.detached { await run(rate, want, samples, ctxBits, cb) }
    return Unmanaged.passRetained(Feed(cont)).toOpaque()
}

@_cdecl("rt_feed")
public func rt_feed(_ h: UnsafeMutableRawPointer, _ p: UnsafePointer<Float>, _ n: Int) {
    Unmanaged<Feed>.fromOpaque(h).takeUnretainedValue().cont.yield(Array(UnsafeBufferPointer(start: p, count: n)))
}

/// End of audio: the rest is finalized in the background, then kind 3 arrives.
@_cdecl("rt_finish")
public func rt_finish(_ h: UnsafeMutableRawPointer) {
    let feed = Unmanaged<Feed>.fromOpaque(h).takeRetainedValue()
    feed.cont.finish()
}

@available(macOS 26, *)
func run(_ rate: Double, _ want: Locale, _ samples: AsyncStream<[Float]>, _ ctxBits: UInt, _ cb: Callback) async {
    let send = { (kind: Int32, s: String) in
        s.withCString { cb(UnsafeMutableRawPointer(bitPattern: ctxBits), kind, $0) }
    }
    var results: Task<Void, Error>?
    do {
        guard let locale = await SpeechTranscriber.supportedLocale(equivalentTo: want) else {
            throw Msg("Live transcript doesn't support \(want.identifier) yet.")
        }
        let tr = SpeechTranscriber(locale: locale, transcriptionOptions: [],
                                   // fastResults: without it Spanish gave no volatile text at all, only final sentences.
                                   reportingOptions: [.volatileResults, .fastResults], attributeOptions: [])
        if let req = try await AssetInventory.assetInstallationRequest(supporting: [tr]) {
            // Audio meanwhile queues up in `samples` and is transcribed once it's ready.
            send(2, "Downloading the speech model for \(locale.identifier)…")
            try await req.downloadAndInstall()
            send(2, "")
        }
        guard let fmt = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [tr]),
              let src = AVAudioFormat(standardFormatWithSampleRate: rate, channels: 1),
              let conv = AVAudioConverter(from: src, to: fmt)
        else { throw Msg("Live transcript: unsupported audio format.") }
        let analyzer = SpeechAnalyzer(modules: [tr])
        let (input, builder) = AsyncStream<AnalyzerInput>.makeStream()
        results = Task {
            for try await r in tr.results {
                send(r.isFinal ? 1 : 0, String(r.text.characters))
            }
        }
        try await analyzer.start(inputSequence: input)
        for await chunk in samples {
            if let buf = convert(chunk, src, fmt, conv) {
                builder.yield(AnalyzerInput(buffer: buf))
            }
        }
        builder.finish()
        try await analyzer.finalizeAndFinishThroughEndOfInput()
        _ = await results?.result
    } catch {
        send(2, (error as? Msg)?.text ?? "Live transcript: \(error.localizedDescription)")
    }
    results?.cancel()
    _ = await results?.result // no callback may run after kind 3
    send(3, "")
}

struct Msg: Error { let text: String; init(_ t: String) { text = t } }

func convert(_ chunk: [Float], _ src: AVAudioFormat, _ fmt: AVAudioFormat, _ conv: AVAudioConverter) -> AVAudioPCMBuffer? {
    guard let inBuf = AVAudioPCMBuffer(pcmFormat: src, frameCapacity: AVAudioFrameCount(chunk.count)) else { return nil }
    inBuf.frameLength = AVAudioFrameCount(chunk.count)
    chunk.withUnsafeBufferPointer { inBuf.floatChannelData![0].update(from: $0.baseAddress!, count: chunk.count) }
    let cap = AVAudioFrameCount(Double(chunk.count) * fmt.sampleRate / src.sampleRate) + 16
    guard let out = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: cap) else { return nil }
    var fed = false
    var err: NSError?
    conv.convert(to: out, error: &err) { _, status in
        if fed { status.pointee = .noDataNow; return nil }
        fed = true
        status.pointee = .haveData
        return inBuf
    }
    return err == nil && out.frameLength > 0 ? out : nil
}
