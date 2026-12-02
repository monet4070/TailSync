using System.Runtime.InteropServices;

namespace TailSync.Wpf;

internal sealed record AudioOutputDevice(string Id, string Name, bool IsDefault);

// Endpoint IDs are the same IMMDevice IDs consumed by the WASAPI worker.
// Enumerating/selecting here never changes the Windows default device.
internal static class WindowsAudioDevices
{
    internal static IReadOnlyList<AudioOutputDevice> Outputs()
    {
        var enumerator = (IDeviceEnumerator)Activator.CreateInstance(Type.GetTypeFromCLSID(new("BCDE0395-E52F-467C-8E3D-C4579291692E"), true)!)!;
        try {
            string? defaultId = null;
            if (enumerator.GetDefaultAudioEndpoint(0, 0, out var current) >= 0) { try { defaultId = Id(current); } finally { Release(current); } }
            Marshal.ThrowExceptionForHR(enumerator.EnumAudioEndpoints(0, 1, out var collection));
            try {
                Marshal.ThrowExceptionForHR(collection.GetCount(out var count)); var devices = new List<AudioOutputDevice>();
                for (uint i = 0; i < count; i++) {
                    Marshal.ThrowExceptionForHR(collection.Item(i, out var device));
                    try {
                        var id = Id(device); Marshal.ThrowExceptionForHR(device.OpenPropertyStore(0, out var store));
                        try {
                            var key = new PropertyKey { Format = new("A45C254E-DF1C-4EFD-8020-67D146A850E0"), Id = 14 };
                            Marshal.ThrowExceptionForHR(store.GetValue(ref key, out var value));
                            try { devices.Add(new(id, value.Type == 31 ? Marshal.PtrToStringUni(value.Pointer) ?? id : id, id == defaultId)); }
                            finally { PropVariantClear(ref value); }
                        } finally { Release(store); }
                    } finally { Release(device); }
                }
                return devices.OrderByDescending(d => d.IsDefault).ThenBy(d => d.Name).ToArray();
            } finally { Release(collection); }
        } finally { Release(enumerator); }
    }
    private static string Id(IDevice device) { Marshal.ThrowExceptionForHR(device.GetId(out var id)); try { return Marshal.PtrToStringUni(id)!; } finally { Marshal.FreeCoTaskMem(id); } }
    private static void Release(object value) { if (Marshal.IsComObject(value)) Marshal.ReleaseComObject(value); }
    [DllImport("ole32.dll")] private static extern int PropVariantClear(ref PropVariant value);
    [StructLayout(LayoutKind.Sequential)] private struct PropertyKey { public Guid Format; public uint Id; }
    [StructLayout(LayoutKind.Explicit, Size = 24)] private struct PropVariant { [FieldOffset(0)] public ushort Type; [FieldOffset(8)] public nint Pointer; }
    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] private interface IDeviceEnumerator {
        [PreserveSig] int EnumAudioEndpoints(int flow, uint state, out IDeviceCollection devices);
        [PreserveSig] int GetDefaultAudioEndpoint(int flow, int role, out IDevice device);
        [PreserveSig] int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IDevice device);
        [PreserveSig] int RegisterEndpointNotificationCallback(nint client);
        [PreserveSig] int UnregisterEndpointNotificationCallback(nint client);
    }
    [ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] private interface IDeviceCollection {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int Item(uint index, out IDevice device);
    }
    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] private interface IDevice {
        [PreserveSig] int Activate(ref Guid iid, uint context, nint parameters, out nint result);
        [PreserveSig] int OpenPropertyStore(uint access, out IPropertyStore store);
        [PreserveSig] int GetId(out nint id);
        [PreserveSig] int GetState(out uint state);
    }
    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)] private interface IPropertyStore {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int GetAt(uint index, out PropertyKey key);
        [PreserveSig] int GetValue(ref PropertyKey key, out PropVariant value);
        [PreserveSig] int SetValue(ref PropertyKey key, ref PropVariant value);
        [PreserveSig] int Commit();
    }
}
