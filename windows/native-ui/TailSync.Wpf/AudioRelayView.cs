using System.Text.Json;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Documents;
using System.Windows.Media;
using System.Windows.Shapes;

namespace TailSync.Wpf;

internal sealed class AudioRelayView : StackPanel
{
    private readonly AudioRelayController _model;
    private readonly TextBlock _heading = Ui.Text("", 24), _phase = Ui.Text("", 12, "Secondary"), _online = Ui.Text("", 12, "Secondary"), _network = Ui.Text("", 13, "Secondary"), _transport = Ui.Text("", 11, "Tertiary"), _metrics = Ui.Text("", 11, "Tertiary"), _networkWarning = Ui.Text("", 11, "Warning"), _percent = Ui.Text("", 12, "Secondary"), _hint = Ui.Text("", 11, "Tertiary"), _outputHint = Ui.Text("", 11, "Tertiary"), _detailText = Ui.Text("", 11, "Secondary");
    private readonly ComboBox _peers = Picker("对端设备"), _outputs = Picker("本机输出"), _addresses = Picker("链路地址");
    private readonly ComboBox _modes = Picker("播放模式");
    private readonly TextBlock _modeHint = Ui.Text("",10,"Secondary");
    private readonly Ellipse _dot = new() { Width = 5, Height = 5, Margin = new(0, 0, 6, 0) };
    private readonly Dictionary<string, RadioButton> _routes = [];
    private readonly Slider _volume = new() { Minimum = 0, Maximum = 1, TickFrequency = .01, SmallChange = .01, LargeChange = .1, IsMoveToPointEnabled = true, MinWidth = 80 };
    private readonly Button _refresh, _check, _primary, _decline, _mute, _export;
    private readonly StackPanel _errorContent = new(), _details = new();
    private readonly Border _error;
    private readonly ToggleButton _disclosure;
    private readonly List<(TextBlock Text, string Zh, string En)> _labels = [];
    private bool _applying;
    private double _beforeMute = .8;
    private string _peerItems = "", _outputItems = "", _addressItems = "";
    internal Slider VolumeControl => _volume;
    internal ComboBox PeerControl => _peers;
    internal ComboBox OutputControl => _outputs;
    internal Button PrimaryControl => _primary;
    internal AudioRelayView(AudioRelayController model)
    {
        _model = model; Margin = new(24, 20, 24, 16); SetResourceReference(TextElement.FontFamilyProperty, "ReadingFont");
        AudioRelayPalette.Apply(Resources);
        _heading.SetResourceReference(TextBlock.FontFamilyProperty, "DisplayFont"); _heading.FontWeight = FontWeights.SemiBold;
        _refresh = Ui.IconButton("refresh", W("刷新声音状态", "Refresh audio status"), async () => await model.Refresh());
        _refresh.SetResourceReference(StyleProperty,"AudioSecondaryButton");_refresh.Width=32;_refresh.Height=32;_refresh.Padding=new(5);
        var state = Ui.Stack(Orientation.Horizontal, 0, _dot, _phase); state.VerticalAlignment = VerticalAlignment.Center;
        var header = new DockPanel { LastChildFill = true, Margin = new(0, 0, 0, 12) };
        var trailing = Ui.Stack(Orientation.Horizontal, 10, state, _refresh); DockPanel.SetDock(trailing, Dock.Right); header.Children.Add(trailing); header.Children.Add(_heading); Children.Add(header);

        var card = new StackPanel(); var connection = new StackPanel { Margin = new(16, 16, 16, 16) };
        _online.MinWidth = 30; _online.TextAlignment = TextAlignment.Right; _online.Margin = new(10, 0, 0, 0);
        var peerAction = new DockPanel(); DockPanel.SetDock(_online, Dock.Right); peerAction.Children.Add(_online); peerAction.Children.Add(_peers);
        connection.Children.Add(Row(Label("对端设备", "Peer"), peerAction));
        var segments = new UniformGrid { Columns = 3 };
        var group = Guid.NewGuid().ToString("N");
        foreach (var route in new[] { "lan", "tailscale", "iroh" }) {
            var id = route; var button = Ui.Name(new RadioButton { GroupName = group, Tag = id, MinHeight = 30 }, AudioRelayState.RouteName(id));
            button.SetResourceReference(StyleProperty, "AudioRouteButton");
            button.Checked += (_, _) => { if (!_applying) model.SelectInterface(id); };
            _routes.Add(id, button); segments.Children.Add(button);
        }
        var segment = new Border { Child = segments, Padding = new(3), CornerRadius = new(9), BorderThickness = new(1) }; segment.SetResourceReference(BackgroundProperty, "InputBrush"); segment.SetResourceReference(Border.BorderBrushProperty, "StrongBorderBrush");
        connection.Children.Add(Row(Label("传输链路", "Route"), segment, 10));
        connection.Children.Add(Row(Label("播放模式", "Mode"),_modes,10));
        _modeHint.Margin=new(76,5,0,0);_modeHint.TextWrapping=TextWrapping.Wrap;connection.Children.Add(_modeHint);
        foreach(var mode in AudioRelayState.Modes) _modes.Items.Add(new ComboBoxItem {Tag=mode,Content=AudioRelayState.ModeName(mode)});
        _modes.SelectionChanged+=(_,_)=>{if(!_applying && _modes.SelectedItem is ComboBoxItem {Tag:string mode})model.SelectMode(mode);};
        _check = Ui.Button("", async () => await model.Evaluate(), "AudioSecondaryButton"); _check.MinHeight = 28; _check.Padding = new(8, 2, 8, 2); _check.Margin = new(6, 0, 0, 0);
        _network.TextWrapping = TextWrapping.NoWrap; _network.TextTrimming = TextTrimming.CharacterEllipsis;
        var networkState = new DockPanel(); DockPanel.SetDock(_transport, Dock.Right); _transport.Margin = new(8, 0, 0, 0); networkState.Children.Add(_transport); networkState.Children.Add(_network);
        var networkLine = new DockPanel(); DockPanel.SetDock(_check, Dock.Right); networkLine.Children.Add(_check); networkLine.Children.Add(networkState);
        var network = Ui.Stack(Orientation.Vertical, 7, networkLine, _metrics, _networkWarning);
        connection.Children.Add(Row(Label("网络状况", "Network"), network, 14)); card.Children.Add(connection); Divide(card);

        var playback = new StackPanel { Margin = new(16, 14, 16, 14) };
        playback.Children.Add(Row(Label("本机输出", "Output"), _outputs));
        _mute = Ui.IconButton("speaker", W("切换静音", "Toggle mute"), () => { if (model.Volume > 0) { _beforeMute = model.Volume; model.SetVolume(0); } else model.SetVolume(_beforeMute); });
        _mute.Width = 26; _mute.Height = 28; _mute.MinHeight = 0;
        AutomationProperties.SetName(_volume, W("接收音量", "Receive volume"));
        _volume.ValueChanged += (_, _) => { if (!_applying) model.SetVolume(_volume.Value); };
        _volume.AddHandler(Thumb.DragStartedEvent, new DragStartedEventHandler((_, _) => model.EditingVolume = true));
        _volume.AddHandler(Thumb.DragCompletedEvent, new DragCompletedEventHandler((_, _) => model.EditingVolume = false));
        var volume = new Grid(); volume.ColumnDefinitions.Add(new() { Width = GridLength.Auto }); volume.ColumnDefinitions.Add(new()); volume.ColumnDefinitions.Add(new() { Width = new(40) });
        _volume.Margin = new(8, 0, 8, 0); _percent.TextAlignment = TextAlignment.Right; volume.Children.Add(_mute); Grid.SetColumn(_volume, 1); volume.Children.Add(_volume); Grid.SetColumn(_percent, 2); volume.Children.Add(_percent);
        playback.Children.Add(Row(Label("接收音量", "Volume"), volume, 10));
        _outputHint.Margin = new(76, 5, 0, 0); playback.Children.Add(_outputHint); card.Children.Add(playback); Divide(card);

        _primary = Ui.Button("", style: "AudioPrimaryButton"); _primary.MinHeight = 36; _primary.MinWidth = 112; _primary.FontWeight = FontWeights.SemiBold; _primary.Padding = new(16, 6, 16, 6);
        _primary.Click += async (_, _) => { if (model.Pending) await model.Accept(); else if (model.Idle) await model.Start(); else await model.Stop(); };
        _decline = Ui.Button("", async () => await model.Stop(), "PlainButton"); _decline.Margin = new(0, 0, 7, 0); _decline.MinHeight = 32;
        var actions = new DockPanel { Margin = new(16, 14, 16, 14) }; var buttons = Ui.Stack(Orientation.Horizontal, 0, _decline, _primary); DockPanel.SetDock(buttons, Dock.Right); actions.Children.Add(buttons); _hint.Margin = new(0, 0, 12, 0); actions.Children.Add(_hint); card.Children.Add(actions);
        var surface = Ui.Surface(card); surface.CornerRadius = new(10); surface.SetResourceReference(Border.BorderBrushProperty, "StrongBorderBrush"); Children.Add(surface);
        _error = new Border { Child = _errorContent, CornerRadius = new(9), Padding = new(12), Margin = new(0, 12, 0, 0), Visibility = Visibility.Collapsed }; _error.SetResourceReference(BackgroundProperty, "WarningSoftBrush"); Children.Add(_error);

        var chevron = new VectorIcon { Kind = "right", Width = 10, Height = 10 }; chevron.SetResourceReference(VectorIcon.StrokeProperty, "TertiaryBrush");
        var disclosureTitle = Label("连接详情", "Connection details"); disclosureTitle.FontSize = 11;
        _disclosure = Ui.Name(new ToggleButton { Content = Ui.Stack(Orientation.Horizontal, 6, chevron, disclosureTitle), HorizontalAlignment = HorizontalAlignment.Left, Margin = new(0, 12, 0, 0), Padding = new(8, 5, 8, 5), MinHeight = 30 }, W("连接详情", "Connection details"));
        _disclosure.SetResourceReference(StyleProperty, "AudioDisclosureButton");
        _disclosure.Checked += (_, _) => { _details.Visibility = Visibility.Visible; chevron.Kind = "down"; };
        _disclosure.Unchecked += (_, _) => { _details.Visibility = Visibility.Collapsed; chevron.Kind = "right"; };
        _details.Visibility = Visibility.Collapsed; _details.Margin = new(14, 8, 0, 0); _details.Children.Add(_detailText); _addresses.Margin = new(0, 8, 0, 0); _details.Children.Add(_addresses);
        _export=Ui.Button(W("诊断报告…","Report…"),async()=>await model.ExportReport(Window.GetWindow(this)),"AudioSecondaryButton");
        _export.Margin=new(10,12,0,0);_export.Padding=new(10,5,10,5);_export.MinHeight=30;
        var footer=new DockPanel {LastChildFill=true};DockPanel.SetDock(_export,Dock.Right);footer.Children.Add(_export);footer.Children.Add(_disclosure);Children.Add(footer);
        var policy = Ui.Button(W("连接与设备…", "Devices & Connections…"), () => MainWindow.Open("connections"), "PlainButton"); policy.FontSize = 11; policy.Margin = new(-6, 5, 0, 0); policy.HorizontalAlignment = HorizontalAlignment.Left; _details.Children.Add(policy); Children.Add(_details);
        _peers.SelectionChanged += (_, _) => { if (!_applying && _peers.SelectedItem is string peer) model.SelectPeer(peer); };
        _outputs.SelectionChanged += async (_, _) => { if (!_applying && _outputs.SelectedItem is ComboBoxItem { Tag: string uid }) await model.SelectOutput(uid); };
        _addresses.SelectionChanged += (_, _) => { if (!_applying && _addresses.SelectedItem is ComboBoxItem { Tag: string id }) model.SelectRoute(id); };
        model.Changed += ModelChanged;
        Loaded += (_, _) => { model.Changed -= ModelChanged; model.Changed += ModelChanged; ThemeService.Changed -= ThemeChanged; ThemeService.Changed += ThemeChanged; Apply(); };
        Unloaded += (_, _) => { model.Changed -= ModelChanged; ThemeService.Changed -= ThemeChanged; };
        Apply();
    }
    private static string W(string zh, string en) => Localizer.Choose(zh, en);
    private TextBlock Label(string zh, string en) { var text = Ui.Text(W(zh, en), 13); _labels.Add((text, zh, en)); return text; }
    private static ComboBox Picker(string name) { var picker = Ui.Name(new ComboBox { MinHeight = 30, FontSize = 13, BorderThickness = new(1), HorizontalAlignment = HorizontalAlignment.Stretch, VerticalContentAlignment = VerticalAlignment.Center }, name); picker.SetResourceReference(StyleProperty, "AudioPicker"); return picker; }
    private static Grid Row(UIElement label, UIElement content, double top = 0)
    {
        var row = new Grid { Margin = new(0, top, 0, 0) }; row.ColumnDefinitions.Add(new() { Width = new(76) }); row.ColumnDefinitions.Add(new());
        if (label is FrameworkElement f) f.Margin = new(0, 0, 8, 0); row.Children.Add(label); Grid.SetColumn(content, 1); row.Children.Add(content); return row;
    }
    private static void Divide(Panel panel) { var line = new Border { Height = 1 }; line.SetResourceReference(BackgroundProperty, "DividerBrush"); panel.Children.Add(line); }
    private void ModelChanged(object? sender, EventArgs e) => Apply();
    private void ThemeChanged(object? sender, EventArgs e) { AudioRelayPalette.Apply(Resources); Apply(); }
    internal void Apply()
    {
        _applying = true;
        try {
            foreach (var (label, zh, en) in _labels) label.Text = W(zh, en);
            AutomationProperties.SetName(_peers, W("对端设备", "Peer device"));
            AutomationProperties.SetName(_outputs, W("本机输出", "Local output"));
            AutomationProperties.SetName(_volume, W("接收音量", "Receive volume"));
            _heading.Text = W("声音接力", "Audio Relay"); var status = _model.Status; var idle = _model.Idle; var active = status.String("phase") == "active";
            _phase.Text = _model.ReadIssue != null ? W("状态待确认", "Status unavailable") : AudioRelayState.PhaseTitle(status);
            _dot.SetResourceReference(Shape.FillProperty, active ? "PositiveBrush" : _model.Pending ? "AccentBrush" : "TertiaryBrush");
            var names = _model.PeerNames.ToList(); if (!idle && !names.Contains(_model.SelectedPeer)) names.Add(_model.SelectedPeer);
            var peerKey = string.Join("|", names); if (_peerItems != peerKey) { _peerItems = peerKey; _peers.ItemsSource = names; }
            _peers.SelectedItem = _model.SelectedPeer; _peers.IsEnabled = idle && _model.CanConfigure && names.Count > 0;
            if (names.Count == 0) { _peers.ItemsSource = new[] { _model.Loading ? W("正在读取…", "Loading…") : W("没有已配对设备", "No paired devices") }; _peers.SelectedIndex = 0; }
            _online.Text = names.Count == 0 ? "" : active || _model.Route?.Online == true ? W("在线", "Online") : W("离线", "Offline");
            foreach (var (id, button) in _routes) { button.Content = AudioRelayState.RouteName(id); button.IsEnabled = idle && _model.CanConfigure && _model.Routes.Any(r => r.Interface == id); button.IsChecked = id == (idle ? _model.Route?.Interface : status.String("active_interface")); }
            AutomationProperties.SetName(_modes,W("播放模式","Playback mode"));
            var shownMode=idle?_model.SelectedMode:status.Object("requested_profile").String("mode","compatibility");
            foreach(var item in _modes.Items.OfType<ComboBoxItem>()){item.Content=AudioRelayState.ModeName((string)item.Tag);if((string)item.Tag==shownMode)_modes.SelectedItem=item;}
            _modes.IsEnabled=idle && _model.CanConfigure && status.Bool("profiles_supported");
            _modeHint.Text=!status.Bool("profiles_supported")?W("更新完整安装包后可使用播放模式与首帧音量保护。","Update the complete app for playback modes and initial volume protection."):!idle?
                (status.Object("active_profile").ValueKind==JsonValueKind.Object?W("已生效：","Active: ")+AudioRelayState.ModeName(status.Object("active_profile").String("mode")):W("请求：","Requested: ")+AudioRelayState.ModeName(shownMode))+(status.String("profile_compatibility")=="legacy_baseline"?W(" · 旧端兼容"," · legacy compatibility"):"")+W("；停止后可切换","; stop to change"):
                shownMode=="compatibility"?W("旧端使用明确的兼容参数。","Explicit baseline for older peers."):shownMode=="latency"?W("较短播放等待；实验模式，实际效果待设备验证。","Shorter waiting; experimental and pending device validation."):W("为短暂波动留更多余量，声音会稍晚；实验模式。","More room for short bursts, with later playback; experimental.");
            _check.Content = W("检测", "Check"); _check.IsEnabled = idle && status.Bool("profiles_supported") && _model.CanConfigure && _model.Route != null;
            var assessment = _model.Assessment; var phase = assessment.String("phase");
            _network.Text = status.String("phase") == "evaluating_network" ? W("检测中…", "Checking…") : active ? W("传输中", "Streaming") : phase == "ready" ? W("适合传输", "Ready for audio") : phase == "rejected" ? W("未达标", "Poor connection") : phase == "expired" ? W("连接时自动重测", "Recheck on connect") : W("连接时自动检测", "Auto-check on connect");
            _network.ToolTip = _network.Text;
            _network.SetResourceReference(TextBlock.ForegroundProperty, active || phase == "ready" ? "PositiveBrush" : phase == "rejected" ? "WarningBrush" : "SecondaryBrush");
            _transport.Text = (active ? (status.Long("live_health_age_ms",long.MaxValue)<3000 ? status.Object("live_health").String("transport") : "") : assessment.String("transport")) switch { "iroh_direct" => W("直连", "Direct"), "iroh_relay" => W("中继", "Relayed"), _ => "" };
            var report=assessment.Object("report");
            var health=status.Object("live_health");var fresh=active && _model.ReadIssue==null && health.ValueKind==JsonValueKind.Object && status.Long("live_health_age_ms",long.MaxValue)<3000;
            _metrics.Text=active?(fresh?Metric(health,"rtt_ms",W("往返","RTT"),"ms")+"  ·  "+W("更新于 ","Updated ")+$"{status.Long("live_health_age_ms")/1000d:0.0}"+W(" 秒前","s ago")+"\n"+(status.String("role")=="receive"?W("最近收包 ","Last receive "):W("最近提交 ","Last submit "))+$"{health.Long("last_media_age_ms")}ms"+W(" 前 · 欠载累计 "," ago · total underruns ")+health.Long("native_underruns"):W("实时数据待更新","Live data unavailable or stale")):
                W("启动前检测 · 非实时","Previous preflight · not live")+(assessment.Long("measured_at_ms")>0?" · "+DateTimeOffset.FromUnixTimeMilliseconds(assessment.Long("measured_at_ms")).LocalDateTime.ToString("T"):"")+"\n"+string.Join("    ",Metric(report,"rtt_p95_ms",W("往返","RTT"),"ms"),Metric(report,"jitter_p95_ms",W("抖动","Jitter"),"ms"),Metric(report,"loss_percent",W("丢包","Loss"),"%"));
            _metrics.Visibility=active || report.ValueKind==JsonValueKind.Object?Visibility.Visible:Visibility.Collapsed;
            _export.Content=W("诊断报告…","Report…");_export.IsEnabled=!_model.Preview;
            _export.ToolTip=status.Bool("diagnostics_storage_degraded")?W("部分记录未写入磁盘，请尽快导出。","Some records could not be saved to disk; export now."):W("选择本次或重连前的报告","Choose this session or an earlier report");
            _networkWarning.Text = W("当前链路未达到声音传输要求，请换一条链路。", "Try another route: this connection did not meet audio requirements."); _networkWarning.Visibility = phase == "rejected" && !active ? Visibility.Visible : Visibility.Collapsed;
            UpdateOutputs(); _outputs.IsEnabled = _model.CanConfigure && status.Bool("output_selection_supported") && _model.Outputs.Count > 0;
            var playbackEnabled = idle || status.String("role") != "send"; _volume.IsEnabled = _mute.IsEnabled = playbackEnabled;
            if (!_model.EditingVolume) _volume.Value = _model.Volume; _percent.Text = $"{_model.Volume * 100:0}%";
            ButtonDesign.SetIcon(_mute, _model.Volume == 0 ? "speaker-off" : "speaker");
            _outputHint.Text = _model.OutputMissing ? W("所选输出已断开，请选择可用设备。", "The selected output disconnected. Choose another device.") : _model.OutputReadError.Length > 0 ? W("无法读取输出设备，刷新后重试。", "Could not read output devices. Refresh to retry.") : !idle && !_model.Pending ? W("停止接力后可更改输出设备", "Stop the relay to change output") : !status.Bool("output_selection_supported") && !_model.Loading ? W("更新完整安装包后可选择输出设备", "Update the complete app to select an output") : "";
            _outputHint.Visibility = _outputHint.Text.Length == 0 ? Visibility.Collapsed : Visibility.Visible;
            _hint.Text = names.Count == 0 ? W("先配对并启用对端设备", "Pair and enable a device first") : _model.Pending ? W("允许后在本机播放", "Plays on this device after acceptance") : idle ? W("对方确认后自动检测并播放", "Checks and plays after acceptance") : status.String("role") == "send" ? W("正在发送本机系统声音", "Sharing this device’s system audio") : W("声音正在本机播放", "Audio plays on this device");
            _primary.Content = _model.Pending ? W("允许接收", "Accept") : idle ? W("发送声音", "Send audio") : status.String("phase") == "evaluating_network" ? W("取消检测", "Cancel check") : W("停止接力", "Stop relay");
            _primary.SetResourceReference(StyleProperty, idle || _model.Pending ? "AudioPrimaryButton" : "AudioSecondaryButton");
            _primary.IsEnabled = _model.Pending ? status.Bool("profiles_supported") && !_model.Busy && _model.ReadIssue == null && !_model.OutputMissing && _model.Outputs.Count > 0 : idle ? _model.CanStart : !_model.Busy && AudioRelayState.HasSession(status);
            _decline.Content = W("拒绝", "Decline"); _decline.Visibility = _model.Pending ? Visibility.Visible : Visibility.Collapsed; _decline.IsEnabled = !_model.Busy;
            _refresh.IsEnabled = !_model.Busy; UpdateIssue();
            _detailText.Text = (active ? W("检测到期不会中断当前接力。", "An expired check does not stop this relay.") : W("发送后对方确认，两端自动检测，通过后开始采集和播放。", "After acceptance, both devices check the route before capture and playback.")) + "\n\n" + W("往返延迟不代表声音总延迟。本机输出仅用于接收；系统默认跟随 Windows，指定设备保持固定。", "RTT is not end-to-end audio latency. Output affects receiving only; system default follows Windows, explicit devices remain fixed.") + (_model.Route is { } route ? "\n\n" + AudioRelayState.RouteName(route.Interface) + " · " + route.Address : "");
            var routes = _model.Routes.Where(r => r.Interface == _model.Route?.Interface).ToArray(); var key = string.Join("|", routes.Select(r => r.Id));
            if (_addressItems != key) { _addressItems = key; _addresses.Items.Clear(); foreach (var r in routes) _addresses.Items.Add(new ComboBoxItem { Content = r.Address, Tag = r.Id }); }
            _addresses.SelectedItem = _addresses.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == _model.SelectedRouteId); _addresses.Visibility = routes.Length > 1 ? Visibility.Visible : Visibility.Collapsed; _addresses.IsEnabled = idle && _model.CanConfigure;
        } finally { _applying = false; }
    }
    private static string Metric(JsonElement report, string name, string label, string unit) => label + " " + (AudioRelayState.Metric(report, name) is double value ? value.ToString(unit == "%" ? "0.0" : "0") + unit : "—");
    private void UpdateOutputs()
    {
        var choices = new List<(string Id, string Name)> { ("", W("系统默认", "System default") + (_model.Outputs.FirstOrDefault(d => d.IsDefault) is { } system ? " · " + system.Name : "")) };
        choices.AddRange(_model.Outputs.Select(d => (d.Id, d.Name))); if (_model.OutputMissing) choices.Add((_model.OutputUid, W("所选设备已断开", "Selected device disconnected")));
        var key = string.Join("|", choices.Select(c => c.Id + c.Name));
        if (_outputItems != key) { _outputItems = key; _outputs.Items.Clear(); foreach (var choice in choices) _outputs.Items.Add(new ComboBoxItem { Content = choice.Name, ToolTip = choice.Name, Tag = choice.Id, IsEnabled = choice.Id != _model.OutputUid || !_model.OutputMissing }); }
        _outputs.SelectedItem = _outputs.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == _model.OutputUid);
        _outputs.ToolTip = (_outputs.SelectedItem as ComboBoxItem)?.Content;
    }
    private void UpdateIssue()
    {
        var issue = _model.Issue; _error.Visibility = issue == null ? Visibility.Collapsed : Visibility.Visible; if (issue == null) return;
        // Keep the main controls stable while status changes; only the fault slot is rebuilt.
        if (_error.Tag as string == issue.ToString()) return; _error.Tag = issue.ToString(); _errorContent.Children.Clear();
        var title = Ui.Text(issue.Title, 12); title.FontWeight = FontWeights.SemiBold;
        var retry = Ui.Button(W("刷新", "Refresh"), async () => { _model.DismissIssue(); await _model.Refresh(); }, "PlainButton"); retry.FontSize = 11; retry.Padding = new(4, 0, 4, 0); retry.MinHeight = 22;
        var close = Ui.IconButton("close", W("关闭提示", "Dismiss"), _model.DismissIssue); close.Width = close.Height = 22; close.IsEnabled = _model.ReadIssue == null;
        var header = new DockPanel(); var buttons = Ui.Stack(Orientation.Horizontal, 2, retry, close); DockPanel.SetDock(buttons, Dock.Right); header.Children.Add(buttons); header.Children.Add(title); _errorContent.Children.Add(header);
        var recovery = Ui.Text(issue.Recovery, 11, "Secondary"); recovery.Margin = new(0, 5, 0, 0); _errorContent.Children.Add(recovery);
        var raw = Ui.Text(issue.Detail, 10, "Secondary"); raw.FontFamily = new("Cascadia Mono, Consolas"); raw.Margin = new(0, 5, 0, 0);
        var details = new Expander { Header = W("错误详情", "Error details"), Content = raw, FontSize = 10, Margin = new(0, 6, 0, 0) }; _errorContent.Children.Add(details);
    }
}
