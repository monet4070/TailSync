import Foundation
import CoreAudio

struct AudioOutputDevice: Identifiable, Equatable {
    let id: String
    let name: String
    let isDefault: Bool
}

enum MacAudioDevices {
    static func outputs() -> [AudioOutputDevice] {
        let system = AudioObjectID(kAudioObjectSystemObject)
        var address = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDevices, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(system, &address, 0, nil, &size) == noErr, size >= MemoryLayout<AudioObjectID>.size else { return [] }
        var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
        guard ids.withUnsafeMutableBytes({ AudioObjectGetPropertyData(system, &address, 0, nil, &size, $0.baseAddress!) }) == noErr else { return [] }
        var defaultID: AudioObjectID = 0
        var defaultSize = UInt32(MemoryLayout<AudioObjectID>.size)
        address.mSelector = kAudioHardwarePropertyDefaultOutputDevice
        _ = AudioObjectGetPropertyData(system, &address, 0, nil, &defaultSize, &defaultID)
        return ids.compactMap { id -> AudioOutputDevice? in
            var streamAddress = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreams, mScope: kAudioDevicePropertyScopeOutput, mElement: kAudioObjectPropertyElementMain)
            var streams: UInt32 = 0
            guard AudioObjectGetPropertyDataSize(id, &streamAddress, 0, nil, &streams) == noErr, streams > 0 else { return nil }
            func string(_ selector: AudioObjectPropertySelector) -> String? {
                var property = AudioObjectPropertyAddress(mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
                var value: CFString = "" as CFString
                var length = UInt32(MemoryLayout<CFString>.size)
                let result = withUnsafeMutablePointer(to: &value) {
                    AudioObjectGetPropertyData(id, &property, 0, nil, &length, $0)
                }
                guard result == noErr else { return nil }
                return value as String
            }
            guard let uid = string(kAudioDevicePropertyDeviceUID), let name = string(kAudioObjectPropertyName) else { return nil }
            return AudioOutputDevice(id: uid, name: name, isDefault: id == defaultID)
        }.sorted { a, b in a.isDefault != b.isDefault ? a.isDefault : a.name.localizedStandardCompare(b.name) == .orderedAscending }
    }
}
