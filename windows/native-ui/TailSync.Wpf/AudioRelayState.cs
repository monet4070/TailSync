using System.Text.Json;

namespace TailSync.Wpf;

internal sealed record AudioRoute(string Hostname, string Interface, string Address, bool Online)
{
    internal string Id => Hostname + "|" + Interface + "|" + Address;
    internal static IReadOnlyList<AudioRoute> Choices(JsonElement peers, JsonElement status) => peers.Object("peers").Items()
        .Where(p => p.Bool("trusted") && p.Bool("enabled"))
        .SelectMany(p => p.Object("routes").Items().Where(r => r.String("address").Length > 0 && status.Object("allowed_interfaces").Items().Any(v => v.GetString() == r.String("interface")))
            .Select(r => new AudioRoute(p.String("hostname"), r.String("interface"), r.String("address"), r.Bool("online") || r.Bool("connected"))))
        .DistinctBy(r => r.Id).ToArray();
}

internal sealed record AudioRelayIssue(string Title, string Recovery, string Detail)
{
    private static string W(string zh, string en) => Localizer.Choose(zh, en);
    internal static AudioRelayIssue Service(string detail) => new(W("暂时无法连接本机服务", "Local service unavailable"), W("确认 TailSync 正在运行，然后刷新重试。", "Check that TailSync is running, then refresh."), detail);
    internal static AudioRelayIssue? From(string reason)
    {
        var value = reason.ToLowerInvariant();
        if (value is "" or "stopped" or "network evaluation passed" or "audio session cancelled" or "audio session ended" or "audio request declined" or "peer stopped audio") return null;
        if (value == "wasapi_capture_stalled")
            return new(W("系统声音采集中断", "System audio capture stalled"), W("确认默认输出可以正常播放，然后重新发送声音。", "Check that the default output can play audio, then send sound again."), reason);
        if (value.StartsWith("wasapi ", StringComparison.Ordinal) && !value.Contains("device error:"))
            return new(W("Windows 音频设备不可用", "Windows audio device unavailable"), W("检查所选输出设备及其访问权限后重试。诊断报告中可查看失败阶段。", "Check the selected output and its access permissions before retrying. The report identifies the failed stage."), reason);
        if(value.Contains("callback exceeds") || value.Contains("both apps must be updated for this audio mode"))
            return new(W("此播放模式暂不可用","Playback mode unavailable"), W("更新双方，或停止后显式选择兼容基线；输出周期过大时可换输出或连续性模式。","Update both apps or choose the compatibility baseline after stopping; for a large output callback, choose another output or continuity mode."), reason);
        if (value.Contains("update") || value.Contains("unsupported") || value.Contains("protocol") || value.Contains("worker is unavailable"))
            return new(W("声音组件需要更新", "Audio components need updating"), W("更新完整安装包，确保界面、后台和声音组件来自同一版本。", "Update the complete app so its interface, service and worker match."), reason);
        if (value.Contains("output") || value.Contains("audio device"))
            return new(W("输出设备不可用", "Output device unavailable"), W("重新连接耳机，或选择可用输出后重新接力。", "Reconnect the device or choose another output before restarting."), reason);
        if (value.Contains("permission") || value.Contains("capture") || value.Contains("no pcm") || value.Contains("cannot open native"))
            return new(W("无法打开系统声音", "System audio could not open"), W("检查 Windows 声音设置及当前播放设备，再重试。", "Check Windows sound settings and the playback device, then retry."), reason);
        if (value.Contains("acceptance") || value.Contains("request expired") || value.Contains("request rejected"))
            return new(W("对方尚未接受接力", "The request was not accepted"), W("请对方打开「声音接力」，准备好接收后再发送。", "Ask the other device to open Audio Relay before sending again."), reason);
        if (value.Contains("paired") || value.Contains("authorized") || value.Contains("identity"))
            return new(W("请检查设备配对", "Check device pairing"), W("在「连接与设备」中确认对端已配对且已启用。", "Check that the peer is paired and enabled in Devices & Connections."), reason);
        if (value.Contains("network") || value.Contains("media path") || value.Contains("connection") || value.Contains("heartbeat") || value.Contains("timed out"))
            return new(W("声音连接遇到问题", "Audio connection interrupted"), W("确认两端在线，重测当前链路，或选择其他链路。", "Check both devices are online, then check this route or choose another."), reason);
        return new(W("本次操作未完成", "The action could not finish"), W("重试本次操作；若仍失败，可展开错误详情。", "Retry the action. Expand the details if it keeps failing."), reason);
    }
}

internal static class AudioRelayState
{
    internal static readonly string[] Modes = ["compatibility", "latency", "continuity"];
    internal static string ModeName(string mode) => mode switch {
        "latency" => Localizer.Choose("延迟优先（实验）", "Latency · experimental"),
        "continuity" => Localizer.Choose("连续性优先（实验）", "Continuity · experimental"),
        _ => Localizer.Choose("兼容基线", "Compatibility baseline") };
    internal static bool ValidProfile(JsonElement profile) {
        if(profile.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined)return true;
        var mode=profile.String("mode");if(!Modes.Contains(mode))return false;
        var expected=mode switch {"latency"=>(20,8,20,1440),"continuity"=>(80,16,40,2048),_=>(30,8,20,3840)};
        return Metric(profile,"version")==1 && Metric(profile,"network_wait_ms")==expected.Item1 && Metric(profile,"jitter_capacity_frames")==expected.Item2 && Metric(profile,"pcm_target_ms")==expected.Item3 && Metric(profile,"max_callback_frames")==expected.Item4;
    }
    internal static bool Idle(JsonElement status) => status.String("phase", "idle") == "idle";
    internal static bool Pending(JsonElement status) => status.String("phase") == "awaiting_acceptance";
    internal static bool HasSession(JsonElement status) => status.Object("session") is { ValueKind: JsonValueKind.Array } session && session.GetArrayLength() == 16;
    internal static string RouteName(string value) => value switch { "lan" => Localizer.Choose("局域网", "LAN"), "tailscale" => "Tailscale", _ => "Iroh" };
    internal static string PhaseTitle(JsonElement status) => status.String("phase", "idle") switch {
        "active" => Localizer.Choose(status.String("role") == "send" ? "正在发送" : "正在接收", status.String("role") == "send" ? "Sending" : "Receiving"),
        "awaiting_acceptance" => Localizer.Choose("接收请求", "Incoming request"),
        "awaiting_remote_acceptance" => Localizer.Choose("等待对方", "Awaiting acceptance"),
        "evaluating_network" => Localizer.Choose("检测中", "Checking"),
        "stopping" => Localizer.Choose("正在停止", "Stopping"),
        "idle" => Localizer.Choose("未开始", "Not started"), _ => Localizer.Choose("连接中", "Connecting") };
    internal static double? Metric(JsonElement report, string name) => report.ValueKind == JsonValueKind.Object && report.TryGetProperty(name, out var value) && value.ValueKind == JsonValueKind.Number && value.TryGetDouble(out var number) && double.IsFinite(number) ? number : null;
}
