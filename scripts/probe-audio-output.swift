// Read-only CoreAudio HAL output properties; does not start an audio device.
import Foundation
import CoreAudio

func address(_ selector: AudioObjectPropertySelector, _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
}
func uint(_ id: AudioObjectID, _ selector: AudioObjectPropertySelector, _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> UInt32? {
    var a=address(selector,scope);var value:UInt32=0;var size=UInt32(MemoryLayout<UInt32>.size)
    return AudioObjectGetPropertyData(id,&a,0,nil,&size,&value)==noErr ? value : nil
}
func double(_ id: AudioObjectID, _ selector: AudioObjectPropertySelector) -> Double? {
    var a=address(selector);var value:Double=0;var size=UInt32(MemoryLayout<Double>.size)
    return AudioObjectGetPropertyData(id,&a,0,nil,&size,&value)==noErr ? value : nil
}
func streams(_ id:AudioObjectID)->[AudioStreamID] {
    var a=address(kAudioDevicePropertyStreams,kAudioObjectPropertyScopeOutput);var size:UInt32=0
    guard AudioObjectGetPropertyDataSize(id,&a,0,nil,&size)==noErr else{return []}
    var values=[AudioStreamID](repeating:0,count:Int(size)/MemoryLayout<AudioStreamID>.size)
    let status=values.withUnsafeMutableBytes {AudioObjectGetPropertyData(id,&a,0,nil,&size,$0.baseAddress!)}
    return status==noErr ? values : []
}
let system=AudioObjectID(kAudioObjectSystemObject)
guard let device=uint(system,kAudioHardwarePropertyDefaultOutputDevice),device != kAudioObjectUnknown else {fatalError("No default output device")}
let streamLatency=streams(device).map {uint($0,kAudioStreamPropertyLatency) as Any? ?? NSNull()}
let result:[String:Any]=[
    "kind":"read_only_coreaudio_output_properties",
    "nominal_device_rate":double(device,kAudioDevicePropertyNominalSampleRate) as Any? ?? NSNull(),
    "io_buffer_device_frames":uint(device,kAudioDevicePropertyBufferFrameSize) as Any? ?? NSNull(),
    "device_latency_device_frames":uint(device,kAudioDevicePropertyLatency,kAudioObjectPropertyScopeOutput) as Any? ?? NSNull(),
    "safety_offset_device_frames":uint(device,kAudioDevicePropertySafetyOffset,kAudioObjectPropertyScopeOutput) as Any? ?? NSNull(),
    "stream_latency_device_frames":streamLatency,
    "scope":"HAL declarations only; not ADC/DAC measured delay and not the fixed 48kHz app ring units"]
let data=try JSONSerialization.data(withJSONObject:result,options:[.sortedKeys,.prettyPrinted])
print(String(decoding:data,as:UTF8.self))
