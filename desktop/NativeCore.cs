using System.Runtime.InteropServices;
using System.Text.Json;

namespace Outpost;

internal static class NativeCore
{
    [DllImport("outpost_native", CallingConvention = CallingConvention.Cdecl)]
    private static extern IntPtr outpost_native_call([MarshalAs(UnmanagedType.LPUTF8Str)] string request);
    [DllImport("outpost_native", CallingConvention = CallingConvention.Cdecl)]
    private static extern void outpost_native_free(IntPtr response);

    internal static JsonElement Call(object request)
    {
        var pointer = outpost_native_call(JsonSerializer.Serialize(request));
        if (pointer == IntPtr.Zero) throw new InvalidOperationException("Native operation failed.");
        try
        {
            using var result = JsonDocument.Parse(Marshal.PtrToStringUTF8(pointer) ?? throw new InvalidDataException("Missing native response."));
            if (result.RootElement.TryGetProperty("error", out var error)) throw new InvalidOperationException(error.GetString());
            return result.RootElement.GetProperty("ok").Clone();
        }
        finally { outpost_native_free(pointer); }
    }
}
