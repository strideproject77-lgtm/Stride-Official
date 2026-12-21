import AVFoundation
import StrideDexFFI

/// Plays the PCM that guest OpenSL ES players produce. The Rust runtime owns a FIFO; this source
/// node pulls 44.1 kHz stereo frames from it on the audio render thread.
final class GuestAudioOutput {
    static let shared = GuestAudioOutput()

    private let lock = NSLock()
    private var engine: AVAudioEngine?

    func start() {
        lock.lock()
        defer { lock.unlock() }
        guard engine == nil else { return }
        guard let format = AVAudioFormat(standardFormatWithSampleRate: 44_100, channels: 2) else { return }
        let engine = AVAudioEngine()
        let node = AVAudioSourceNode(format: format) { _, _, frameCount, audioBufferList -> OSStatus in
            let buffers = UnsafeMutableAudioBufferListPointer(audioBufferList)
            guard buffers.count >= 2,
                  let leftRaw = buffers[0].mData, let rightRaw = buffers[1].mData else { return noErr }
            let left = leftRaw.assumingMemoryBound(to: Float.self)
            let right = rightRaw.assumingMemoryBound(to: Float.self)
            let total = Int(frameCount)
            var done = 0
            var scratch = [Int16](repeating: 0, count: 2048 * 2)
            while done < total {
                let chunk = min(2048, total - done)
                scratch.withUnsafeMutableBufferPointer { pointer in
                    if let base = pointer.baseAddress {
                        _ = stride_runtime_pull_audio(base, UInt32(chunk))
                    }
                }
                for index in 0..<chunk {
                    left[done + index] = Float(scratch[index * 2]) / 32768.0
                    right[done + index] = Float(scratch[index * 2 + 1]) / 32768.0
                }
                done += chunk
            }
            return noErr
        }
        engine.attach(node)
        engine.connect(node, to: engine.mainMixerNode, format: format)
        do {
            try AVAudioSession.sharedInstance().setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try AVAudioSession.sharedInstance().setActive(true)
            try engine.start()
            self.engine = engine
        } catch {
            self.engine = nil
        }
    }

    func stop() {
        lock.lock()
        defer { lock.unlock() }
        engine?.stop()
        engine = nil
    }
}
