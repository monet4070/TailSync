using System.IO;
using System.Text.Json;

namespace TailSync.Wpf;

internal sealed class AudioRelayController : IDisposable
{
    internal delegate Task<JsonElement> Request(string command, object? args, CancellationToken token);
    private readonly Request _request;
    private readonly CancellationTokenSource _lifetime = new();
    private CancellationTokenSource? _volumeDelay;
    private bool _refreshing, _disposed;
    private long _revision;
    private string _dismissed = "";
    internal event EventHandler? Changed;
    internal JsonElement Status { get; private set; }
    internal JsonElement Peers { get; private set; }
    internal IReadOnlyList<AudioOutputDevice> Outputs { get; private set; } = [];
    internal string SelectedPeer { get; private set; } = "";
    internal string SelectedMode { get; private set; } = "compatibility";
    internal string SelectedRouteId { get; private set; } = "";
    internal double Volume { get; private set; } = .8;
    internal bool EditingVolume { get; set; }
    internal bool Busy { get; private set; }
    internal bool Loading { get; private set; } = true;
    internal bool Preview { get; }
    internal AudioRelayIssue? ReadIssue { get; private set; }
    internal AudioRelayIssue? ActionIssue { get; private set; }
    internal string OutputReadError { get; private set; } = "";
    internal bool Idle => AudioRelayState.Idle(Status);
    internal bool Pending => AudioRelayState.Pending(Status);
    internal string OutputUid => Status.String("output_device_uid");
    internal bool OutputMissing => OutputUid.Length > 0 && !Outputs.Any(d => d.Id == OutputUid);
    internal IReadOnlyList<string> PeerNames => Peers.Object("peers").Items().Where(p => p.Bool("trusted") && p.Bool("enabled")).Select(p => p.String("hostname")).Distinct().ToArray();
    internal IReadOnlyList<AudioRoute> Routes => AudioRoute.Choices(Peers, Status).Where(r => r.Hostname == SelectedPeer).ToArray();
    internal AudioRoute? Route => Routes.FirstOrDefault(r => r.Id == SelectedRouteId);
    internal bool CanConfigure => !Busy && ReadIssue == null && (Idle || Pending);
    internal bool CanStart => Idle && !Busy && ReadIssue == null && Status.Bool("available") && Status.Bool("profiles_supported") && Route != null;
    internal AudioRelayIssue? Issue => ReadIssue ?? ActionIssue ?? (!Loading && !Status.Bool("available") ? AudioRelayIssue.From("audio worker is unavailable; update the complete app") : Status.String("reason") == _dismissed ? null : AudioRelayIssue.From(Status.String("reason")));
    internal JsonElement Assessment => Status.Object("networks").Items().FirstOrDefault(n => n.String("hostname") == SelectedPeer && n.String("interface") == (Idle ? Route?.Interface : Status.String("active_interface")) && n.String("address") == (Idle ? Route?.Address : Status.String("active_address")) && n.Object("profile").String("mode", "compatibility") == (Idle ? SelectedMode : Status.Object("requested_profile").String("mode", "compatibility")));

    internal AudioRelayController(Request? request = null, bool preview = false)
    {
        _request = request ?? ((command, args, token) => NativeBackend.InvokeAsync<JsonElement>(command, args, token));
        Preview = preview;
        if (!preview) Volume = AudioRelayPreferences.Load().Volume;
    }
    internal async Task Refresh(bool devices = true)
    {
        if (_disposed || _refreshing || Busy || Preview) return;
        _refreshing = true; var revision = _revision;
        try {
            var status = await _request("audio_status", null, _lifetime.Token);
            var peers = devices ? await _request("get_peers", null, _lifetime.Token) : Peers;
            if (_disposed || revision != _revision) return;
            Peers = peers.Clone(); Apply(status); ReadIssue = null;
            if (devices) RefreshOutputs();
        } catch (OperationCanceledException) when (_lifetime.IsCancellationRequested) { }
        catch (Exception error) { if (!_disposed && revision == _revision) ReadIssue = AudioRelayIssue.Service(error.Message); }
        finally { _refreshing = false; Loading = false; Notify(); }

    }
    internal void RefreshOutputs()
    {
        if (Preview) return;
        try { Outputs = WindowsAudioDevices.Outputs(); OutputReadError = ""; }
        catch (Exception error) { OutputReadError = error.Message; }
    }
    private void Apply(JsonElement status)
    {
        if (status.String("reason") != Status.String("reason") || status.Object("session").ToString() != Status.Object("session").ToString()) _dismissed = "";
        if(!AudioRelayState.ValidProfile(status.Object("requested_profile")) || !AudioRelayState.ValidProfile(status.Object("active_profile")) || (status.Object("active_profile").ValueKind==JsonValueKind.Object && status.Object("active_profile").String("mode")!=status.Object("requested_profile").String("mode"))) throw new InvalidDataException("audio profile response mismatch; update the complete app bundle");
        Status = status.Clone();
        if(!EditingVolume && _volumeDelay==null && Status.String("phase")=="active" && Status.String("role")=="receive" && AudioRelayState.Metric(Status,"volume") is double actual) Volume=Math.Clamp(actual,0,1);
        Reconcile();
    }
    private void Reconcile()
    {
        if (!Idle) SelectedPeer = Status.String("peer");
        else if (!PeerNames.Contains(SelectedPeer)) SelectedPeer = PeerNames.FirstOrDefault() ?? "";
        if (!Idle) SelectedRouteId = Routes.FirstOrDefault(r => r.Interface == Status.String("active_interface") && r.Address == Status.String("active_address"))?.Id ?? "";
        else if (!Routes.Any(r => r.Id == SelectedRouteId)) SelectedRouteId = Routes.FirstOrDefault(r => r.Online)?.Id ?? Routes.FirstOrDefault()?.Id ?? "";
    }
    internal void SelectPeer(string peer) { if (!Idle || !CanConfigure) return; SelectedPeer = peer; Reconcile(); Notify(); }
    internal void SelectRoute(string id) { if (!Idle || !CanConfigure || !Routes.Any(r => r.Id == id)) return; SelectedRouteId = id; Notify(); }
    internal void SelectInterface(string value) => SelectRoute(Routes.FirstOrDefault(r => r.Interface == value && r.Online)?.Id ?? Routes.FirstOrDefault(r => r.Interface == value)?.Id ?? "");
    internal void SelectMode(string mode) { if (!Idle || !CanConfigure || !Status.Bool("profiles_supported") || !AudioRelayState.Modes.Contains(mode)) return; SelectedMode=mode; Notify(); }
    internal Task Start() => CanStart ? RouteCommand("audio_start") : Task.CompletedTask;
    internal Task Evaluate() => Idle && Status.Bool("profiles_supported") && Route != null && ReadIssue == null ? RouteCommand("audio_evaluate") : Task.CompletedTask;
    private Task RouteCommand(string command) => Route is { } route ? Perform(command, new { hostname = route.Hostname, address = route.Address, @interface = route.Interface, mode = SelectedMode }) : Task.CompletedTask;
    internal Task Accept() => Pending && Status.Bool("profiles_supported") && !OutputMissing && ReadIssue == null && AudioRelayState.HasSession(Status) ? Perform("audio_accept", new { session = Status.Object("session").Clone(), volume = Volume }) : Task.CompletedTask;
    internal Task Stop() => SessionCommand("audio_stop");
    private Task SessionCommand(string command) => AudioRelayState.HasSession(Status) ? Perform(command, new { session = Status.Object("session").Clone() }) : Task.CompletedTask;
    internal Task SelectOutput(string uid) => CanConfigure && Status.Bool("output_selection_supported") ? Perform("audio_output", new { uid = uid.Length > 0 ? uid : null }) : Task.CompletedTask;
    private async Task Perform(string command, object args)
    {
        if (Busy || _disposed) return;
        Busy = true; ActionIssue = null; ++_revision; Notify();
        try { var next = await _request(command, args, _lifetime.Token); if (!_disposed) { Apply(next); ReadIssue = null; } }
        catch (OperationCanceledException) when (_lifetime.IsCancellationRequested) { }
        catch (Exception error) { if (!_disposed) ActionIssue = AudioRelayIssue.From(error.Message); }
        finally { Busy = false; Notify(); }
    }
    internal void SetVolume(double value)
    {
        if (!double.IsFinite(value) || _disposed) return;
        Volume = Math.Clamp(value, 0, 1); _volumeDelay?.Cancel(); _volumeDelay?.Dispose();
        var delay = CancellationTokenSource.CreateLinkedTokenSource(_lifetime.Token); _volumeDelay = delay;
        _ = DebounceVolume(delay); Notify();
    }
    private async Task DebounceVolume(CancellationTokenSource delay)
    {
        try { await Task.Delay(150, delay.Token); if (!Preview) { AudioRelayPreferences.SaveVolume(Volume); await SendVolume(Volume); } }
        catch (OperationCanceledException) { }
        finally {if(ReferenceEquals(_volumeDelay,delay)){_volumeDelay=null;delay.Dispose();}}
    }
    private async Task SendVolume(double value)
    {
        if (Status.String("phase") != "active" || Status.String("role") != "receive" || !AudioRelayState.HasSession(Status) || _disposed) return;
        var session = Status.Object("session").Clone();
        try { await _request("audio_volume", new { session, volume = value }, _lifetime.Token); }
        catch (OperationCanceledException) when (_lifetime.IsCancellationRequested) { }
        catch (Exception error) { if (!_disposed && Status.Object("session").ToString() == session.ToString()) { ActionIssue = AudioRelayIssue.From(error.Message); Notify(); } }
    }
    internal void DismissIssue() { if (ReadIssue != null) return; ActionIssue = null; _dismissed = Status.String("reason"); Notify(); }
    internal void SetFixture(JsonElement status, JsonElement peers, IReadOnlyList<AudioOutputDevice> outputs)
    {
        if (!Preview) throw new InvalidOperationException("Fixtures require an explicit UI preview controller");
        Peers = peers.Clone(); Outputs = outputs; Apply(status); Loading = false; Notify();
    }
    internal async Task ExportReport(System.Windows.Window? owner)
    {
        if (Preview || _disposed) return;
        try {
            var list=await _request("audio_reports",null,_lifetime.Token);
            var reports=list.Object("reports").Items().Select(r=>r.Clone()).ToArray();
            if(reports.Length==0){System.Windows.MessageBox.Show(owner,"尚无声音会话报告 / No audio session report yet","TailSync");return;}
            var picker=new System.Windows.Controls.ComboBox {MinWidth=390,Margin=new(0,12,0,12)};
            foreach(var r in reports) picker.Items.Add(new System.Windows.Controls.ComboBoxItem {Tag=r.String("report_id"),Content=$"{DateTimeOffset.FromUnixTimeMilliseconds(r.Long("started_ms")).LocalDateTime:g} · {r.String("role")} · {r.String("code")}"});
            var selected=Array.FindIndex(reports,r=>r.String("code") is not ("normal_stop" or "incomplete_or_active"));picker.SelectedIndex=Math.Max(0,selected);
            var body=new System.Windows.Controls.StackPanel {Margin=new(20)};
            body.Children.Add(new System.Windows.Controls.TextBlock {Text=Localizer.Choose("选择本次或重连前的故障报告。不包含声音、设备地址或密钥，可附到 issue。","Choose this session or an earlier failure. No audio, device addresses or keys are included. Attach the saved report to your issue."),TextWrapping=System.Windows.TextWrapping.Wrap,MaxWidth=440});
            body.Children.Add(picker);
            var save=new System.Windows.Controls.Button {Content=Localizer.Choose("导出…","Export…"),Padding=new(15,6,15,6),HorizontalAlignment=System.Windows.HorizontalAlignment.Right};body.Children.Add(save);
            var dialog=new System.Windows.Window {Title=Localizer.Choose("导出声音诊断","Export audio diagnostics"),Owner=owner,Content=body,SizeToContent=System.Windows.SizeToContent.WidthAndHeight,ResizeMode=System.Windows.ResizeMode.NoResize,WindowStartupLocation=System.Windows.WindowStartupLocation.CenterOwner};
            save.Click+=async (_,_)=>{
                save.IsEnabled=false;
                try {
                    var id=(picker.SelectedItem as System.Windows.Controls.ComboBoxItem)?.Tag as string;
                    var export=await _request("audio_export_report",new {report_id=id},_lifetime.Token);
                    var panel=new Microsoft.Win32.SaveFileDialog {FileName=export.String("filename"),Filter="Diagnostic report (*.md)|*.md",DefaultExt=".md",AddExtension=true};
                    if(panel.ShowDialog(dialog)==true){await File.WriteAllTextAsync(panel.FileName,export.String("markdown"),new System.Text.UTF8Encoding(false));dialog.Close();}
                } catch(Exception e){System.Windows.MessageBox.Show(dialog,e.Message,Localizer.Choose("导出失败","Export failed"));}
                finally{save.IsEnabled=true;}
            };
            dialog.ShowDialog();
        } catch(Exception) {
            var panel=new Microsoft.Win32.SaveFileDialog {FileName=$"TailSync-audio-client-{DateTimeOffset.UtcNow.ToUnixTimeSeconds()}.md",Filter="Diagnostic report (*.md)|*.md",DefaultExt=".md",AddExtension=true};
            if(panel.ShowDialog(owner)==true){
                var version=typeof(AudioRelayController).Assembly.GetName().Version?.ToString()??"unknown";
                var text=$"# TailSync audio client report\n\nScope: frontend only; backend diagnostics unavailable. This does not establish the disconnection cause.\nTime: {DateTimeOffset.Now:o}\nApp: {version}\nOS: {Environment.OSVersion.VersionString}\nError: diagnostic_backend_unavailable\n\n## Issue description / 问题描述\n\n- What happened / 发生了什么：\n- Time, timezone and direction / 时间、时区与方向：\n- Reproduction steps / 复现步骤：\n\nNo audio, keys, hostnames, addresses, raw errors or clipboard content are included.\n";
                try {await File.WriteAllTextAsync(panel.FileName,text,new System.Text.UTF8Encoding(false));}
                catch(Exception saveError){System.Windows.MessageBox.Show(owner,saveError.Message,Localizer.Choose("保存失败","Save failed"));}
            }
        }
    }
    private void Notify() { if (!_disposed) Changed?.Invoke(this, EventArgs.Empty); }
    public void Dispose() { if (_disposed) return; _disposed = true; ++_revision; _volumeDelay?.Cancel(); _volumeDelay?.Dispose(); _lifetime.Cancel(); _lifetime.Dispose(); }
}

internal sealed record AudioRelayPreferences(double Width = 430, double Height = 610, double Volume = .8)
{
    private static string PathName => Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "TailSync", "wpf-audio-window.json");
    internal static AudioRelayPreferences Load()
    {
        try {
            var state = JsonSerializer.Deserialize<AudioRelayPreferences>(File.ReadAllText(PathName));
            return state != null && double.IsFinite(state.Width) && double.IsFinite(state.Height) && double.IsFinite(state.Volume) ? state with { Width = Math.Clamp(state.Width, 400, 1200), Height = Math.Clamp(state.Height, 440, 1200), Volume = Math.Clamp(state.Volume, 0, 1) } : new();
        } catch (Exception e) when (e is IOException or JsonException or UnauthorizedAccessException) { return new(); }
    }
    internal static void SaveVolume(double value) => Save(Load() with { Volume = value });
    internal static AudioRelayPreferences Normalize(AudioRelayPreferences state) => new(
        double.IsFinite(state.Width) ? Math.Clamp(state.Width, 400, 1200) : 430,
        double.IsFinite(state.Height) ? Math.Clamp(state.Height, 440, 1200) : 610,
        double.IsFinite(state.Volume) ? Math.Clamp(state.Volume, 0, 1) : .8);
    internal static void Save(AudioRelayPreferences state)
    {
        try { Directory.CreateDirectory(Path.GetDirectoryName(PathName)!); File.WriteAllText(PathName, JsonSerializer.Serialize(Normalize(state))); }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { System.Diagnostics.Debug.WriteLine(e.Message); }
    }
}
