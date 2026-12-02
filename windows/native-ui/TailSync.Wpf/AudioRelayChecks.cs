using System.IO;
using System.Text.Json;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Media;

namespace TailSync.Wpf;

// Opt-in UI fixtures and fake-service race checks. No pairing, capture, audio
// session or preference mutation occurs in this process.
internal static class AudioRelayChecks
{
    private static JsonElement Json(object value) => JsonSerializer.SerializeToElement(value);
    private static readonly int[] Session = Enumerable.Range(0, 16).ToArray();
    private static JsonElement Peers(bool empty = false) => Json(new { peers = empty ? Array.Empty<object>() : new object[] {
        new { hostname = "MacBook Air", trusted = true, enabled = true, routes = new[] {
            new { address = "192.168.1.20:19890", @interface = "lan", online = true },
            new { address = "100.93.125.91:19890", @interface = "tailscale", online = true },
            new { address = "test-node", @interface = "iroh", online = true } } },
        new { hostname = "Untrusted", trusted = false, enabled = true, routes = Array.Empty<object>() } } });
    private static object Profile(string mode="compatibility") {
        var tuple=mode switch {"latency"=>(20,8,20,1440),"continuity"=>(80,16,40,2048),_=>(30,8,20,3840)};
        return new {version=1,mode,network_wait_ms=tuple.Item1,jitter_capacity_frames=tuple.Item2,pcm_target_ms=tuple.Item3,max_callback_frames=tuple.Item4};
    }
    private static JsonElement Status(string phase = "idle", string role = "send", string network = "expired", string? reason = null, string? output = null, string mode="compatibility") => Json(new {
        available = true, profiles_supported = true, output_selection_supported = true, output_device_uid = output, allowed_interfaces = new[] { "lan", "tailscale", "iroh" },
        diagnostics_supported=true,diagnostics_storage_degraded=false,
        live_health_age_ms=300,live_health=phase=="active"?new {rtt_ms=12,transport="lan",last_media_age_ms=3,native_underruns=0}:null,
        requested_profile=phase=="idle"?null:Profile(mode),active_profile=phase=="active"?Profile(mode):null,profile_compatibility="profile_v1",
        phase, role, peer = phase == "idle" ? "" : "MacBook Air", session = phase == "idle" ? null : Session,
        active_interface = "lan", active_address = "192.168.1.20:19890", active_transport = "udp",
        reason, networks = new[] { new { profile=Profile(mode),hostname = "MacBook Air", @interface = "lan", address = "192.168.1.20:19890", phase = network,
            transport = "udp", report = new { rtt_p95_ms = 14, jitter_p95_ms = 7, loss_percent = .2 } } } });

    internal static async Task Run(App app, string directory)
    {
        Directory.CreateDirectory(directory); var checks = new List<string>(); var captures = new List<string>(); string? failure = null;
        void Check(bool value, string label) { if (!value) throw new InvalidOperationException(label); checks.Add(label); }
        var devices = Array.Empty<AudioOutputDevice>();
        try {
            if (Environment.GetEnvironmentVariable("TAILSYNC_AUDIO_PACKAGE_CHECK") == "1") {
                try {
                    await NativeBackend.StartAsync(isolatedRoot: Path.Combine(directory, "isolated-backend"));
                    Check(NativeBackend.IsConnected && NativeBackend.IsIsolated && !NativeBackend.NetworkEnabled && NativeBackend.SupportsAudio,
                        "Packaged WPF authenticates to its isolated backend with audio bridge protocol 3 and networking disabled");
                    var before = await NativeBackend.InvokeAsync<JsonElement>("audio_reports");
                    Check(before.Object("reports").Items().Count() == 0, "Isolated report store starts without user reports");
                    var fixture = Path.Combine(directory,"report-fixture.json");
                    if (File.Exists(fixture)) {
                        var report = JsonDocument.Parse(await File.ReadAllTextAsync(fixture)).RootElement.Clone();
                        var reportDirectory = Path.Combine(directory,"isolated-backend","audio-reports");
                        Directory.CreateDirectory(reportDirectory);
                        File.Copy(fixture,Path.Combine(reportDirectory,report.String("report_id")+".json"));
                        var reports = await NativeBackend.InvokeAsync<JsonElement>("audio_reports");
                        var failed = reports.Object("reports").Items().Single();
                        var exported = await NativeBackend.InvokeAsync<JsonElement>("audio_export_report", new { report_id = failed.String("report_id") });
                        Check(exported.String("markdown").Contains("Structured evidence") && exported.String("markdown").Contains(report.String("correlation_id")), "Persisted synthetic report exports through the packaged WPF bridge");
                    }
                } finally { await NativeBackend.StopAsync(); }
            }
            devices = WindowsAudioDevices.Outputs().ToArray();
            Check(devices.Length > 0 && devices.All(d => d.Id.Length > 0 && d.Name.Length > 0), "Actual Windows render endpoints expose names and WASAPI IDs");
            Check(AudioRelayPreferences.Normalize(new(double.NegativeInfinity, double.NaN, double.PositiveInfinity)) == new AudioRelayPreferences(), "Destroyed-window geometry and non-finite preferences fall back to valid compact defaults");
            await File.WriteAllTextAsync(Path.Combine(directory, "devices.json"), JsonSerializer.Serialize(devices));
            Check(AudioRelayState.Metric(Json(new { rtt_p95_ms = (double?)null }), "rtt_p95_ms") == null && AudioRelayState.Metric(Json(new { rtt_p95_ms = "bad" }), "rtt_p95_ms") == null,
                "Missing and malformed network metrics remain unknown without throwing");
            using (var activation = new WindowsIntegration("audio-ui-check-" + Guid.NewGuid().ToString("N"))) {
                var received = new TaskCompletionSource<string>();
                activation.Activated += (_, _) => received.TrySetResult(activation.RequestedWindow);
                activation.Listen(); await activation.ActivateAsync(null, "audio");
                Check(await received.Task.WaitAsync(TimeSpan.FromSeconds(3)) == "audio", "Single-instance activation forwards the audio window instead of opening history");
            }
            var requests = new List<(string Command, JsonElement Args)>();
            using (var controller = new AudioRelayController((command, args, token) => {
                requests.Add((command, Json(args!))); return Task.FromResult(command == "get_peers" ? Peers() : command == "audio_start" ? Status("awaiting_remote_acceptance") : Status());
            }, preview: true)) {
                controller.SetFixture(Status(network: "expired"), Peers(), devices);
                Check(controller.PeerNames.SequenceEqual(new[] { "MacBook Air" }) && controller.Routes.Count == 3, "Only trusted enabled peers are selectable; all three supported routes remain available");
                Check(controller.CanStart, "Expired manual check does not block automatic one-click start");
                controller.SelectMode("latency");
                await controller.Start(); Check(requests.Last().Args.String("mode")=="latency","Selected mode is included in the start transaction"); Check(requests.Last().Command == "audio_start" && requests.Last().Args.String("interface") == "lan", "Send uses the selected peer and route");
                await controller.Stop(); Check(requests.Last().Command == "audio_stop" && requests.Last().Args.Object("session").ToString() == Json(Session).ToString(), "Stop carries the exact session identity");
                controller.SetFixture(Status("awaiting_acceptance", "receive", output: "disconnected"), Peers(), devices);
                var before = requests.Count; await controller.Accept(); Check(controller.OutputMissing && requests.Count == before, "A disconnected explicit output blocks acceptance until corrected");
                controller.SetFixture(Status("awaiting_acceptance","receive"),Peers(),devices);controller.SetVolume(0);
                await controller.Accept();Check(requests.Last().Command=="audio_accept" && AudioRelayState.Metric(requests.Last().Args,"volume")==0,"Acceptance carries zero initial volume atomically");
                controller.SetFixture(Status(), Peers(), devices); controller.SelectInterface("tailscale"); await controller.Start();
                Check(requests.Last().Args.String("interface") == "tailscale", "Changing link changes the next start request");
                controller.SetFixture(Status(network: "rejected"), Peers(), devices); Check(controller.CanStart, "Rejected cached result can be re-evaluated automatically by a new request");
                controller.SelectMode("continuity");
                Check(controller.Assessment.ValueKind == JsonValueKind.Undefined, "A cached assessment for another mode is not reused");
                controller.SetFixture(Status("active", "receive", mode: "continuity"), Peers(), devices);
                controller.SelectMode("latency");
                Check(controller.SelectedMode == "continuity" && !controller.CanStart, "An active session requires stopping before changing mode");
                var old = Json(new { available = true, phase = "idle", allowed_interfaces = new[] { "lan" } });
                controller.SetFixture(old, Peers(), devices);
                Check(!controller.CanStart, "An older local backend cannot silently ignore the selected mode or initial volume");
                var malformed = JsonSerializer.SerializeToNode(Status("active"))!;
                malformed["active_profile"]!["network_wait_ms"] = 80;
                var rejected = false;
                try { controller.SetFixture(JsonSerializer.SerializeToElement(malformed), Peers(), devices); }
                catch (InvalidDataException) { rejected = true; }
                Check(rejected, "Malformed active profile parameters are rejected");
            }
            // A poll started before a command must never replace the newer command result.
            var delayed = new TaskCompletionSource<JsonElement>(); var first = true;
            using (var controller = new AudioRelayController((command, args, token) => {
                if (command == "audio_status" && first) { first = false; return Task.FromResult(Status()); }
                if (command == "audio_status") return delayed.Task;
                return Task.FromResult(command == "get_peers" ? Peers() : Status("awaiting_remote_acceptance"));
            })) {
                await controller.Refresh(); var poll = controller.Refresh(false); await controller.Start(); delayed.SetResult(Status()); await poll;
                Check(controller.Status.String("phase") == "awaiting_remote_acceptance", "Late status poll cannot overwrite an in-flight/newer start");
            }
            foreach (var spec in new[] { ("zh-CN", "light", "canvas", 430d), ("zh-CN", "dark", "canvas", 430d), ("en", "light", "canvas", 400d), ("zh-CN", "light", "flux", 430d) }) {
                Localizer.SetLocale(spec.Item1); ThemeService.Apply(spec.Item2, spec.Item3);
                if (spec.Item3 == "flux") Check(((SolidColorBrush)app.FindResource("AccentBrush")).Color == Color.FromRgb(20, 121, 112), "Alternate theme resolves its own accent rather than falling back to Canvas");
                foreach (var state in new[] { "idle", "awaiting_acceptance", "active-send", "active-receive", "error", "empty", "latency", "continuity" }) {
                    using var controller = new AudioRelayController((_, _, _) => throw new InvalidOperationException("Fixture must not call the backend"), preview: true);
                    var phase = state.StartsWith("active") ? "active" : state == "awaiting_acceptance" ? state : "idle";
                    controller.SetFixture(Status(phase, state == "active-receive" || state == "awaiting_acceptance" ? "receive" : "send", reason: state == "error" ? "audio network heartbeat timed out" : null), Peers(state == "empty"), devices);
                    if (state is "latency" or "continuity") controller.SelectMode(state);
                    var window = new AudioRelayWindow(controller) { Width = spec.Item4, ShowActivated = false, ShowInTaskbar = false,
                        WindowStartupLocation = WindowStartupLocation.Manual, Left = SystemParameters.VirtualScreenWidth + 100, Top = 80 };
                    window.Show(); await Task.Delay(100); window.UpdateLayout(); var view = window.AudioView; var slider = view.VolumeControl;
                    Color Paint(string key) => ((SolidColorBrush)view.FindResource(key + "Brush")).Color;
                    foreach (var foreground in new[] { "Primary", "Secondary", "Tertiary" })
                        Check(AudioRelayPalette.Contrast(Paint(foreground), Paint("Surface")) >= 4.5, $"{spec}/{state}: {foreground} text contrast is at least 4.5:1");
                    Check(AudioRelayPalette.Contrast(Paint("StrongBorder"), Paint("Input")) >= 3, $"{spec}/{state}: control outlines contrast at least 3:1");
                    Check(view.PeerControl.BorderThickness.Left >= 1 && view.OutputControl.BorderThickness.Left >= 1, $"{spec}/{state}: both selectors expose visible outlines");
                    if (view.PrimaryControl.IsEnabled && (phase == "idle" || phase == "awaiting_acceptance")) {
                        Check(AudioRelayPalette.Contrast(((SolidColorBrush)view.PrimaryControl.Foreground).Color, ((SolidColorBrush)view.PrimaryControl.Background).Color) >= 4.5, $"{spec}/{state}: primary action label contrasts its actual fill at least 4.5:1");
                        Check(view.PrimaryControl.MinHeight >= 36 && view.PrimaryControl.MinWidth >= 112, $"{spec}/{state}: main action has a prominent target");
                    }
                    Check(view.PrimaryControl.IsEnabled == (state != "empty"), $"{spec}/{state}: main action matches session and peer availability");
                    Check(slider.IsEnabled == (state != "active-send"), $"{spec}/{state}: volume controls apply to receiving");
                    foreach (var control in new FrameworkElement[] { view.PeerControl, view.OutputControl, view.PrimaryControl, slider }) {
                        var bounds = control.TransformToAncestor(window).TransformBounds(new Rect(control.RenderSize));
                        Check(bounds.Left >= 0 && bounds.Right <= window.ActualWidth + .5 && bounds.Top >= 0 && bounds.Bottom <= window.ActualHeight + .5, $"{spec}/{state}: {control.GetType().Name} fits compact window");
                    }
                    view.Apply(); Check(ReferenceEquals(slider, view.VolumeControl), $"{spec}/{state}: refresh preserves volume drag target");
                    var path = $"audio-{spec.Item1}-{spec.Item2}-{spec.Item3}-{state}.png"; QualityChecks.Capture(window, Path.Combine(directory, path)); captures.Add(path);
                    if (state == "idle") {
                        Check(QualityChecks.Descendants(window).OfType<ScrollViewer>().First().ScrollableHeight < .5, $"{spec}: idle view fits without scrolling");
                        view.OutputControl.IsDropDownOpen = true; await Task.Delay(70);
                        Check(view.OutputControl.Template.FindName("PART_Popup", view.OutputControl) is Popup { IsOpen: true }, $"{spec}: real output picker opens");
                        view.OutputControl.IsDropDownOpen = false;
                    }
                    window.Close();
                }
            }
        } catch (Exception error) { failure = error.ToString(); }
        await File.WriteAllTextAsync(Path.Combine(directory, "audio-ui-checks.json"), JsonSerializer.Serialize(new {
            passed = failure == null, checks, failure, captures, devices, evidence = "Native Windows WPF fixture renders and fake-service race tests; actual MMDevice endpoint enumeration. No real audio transmitted."
        }, new JsonSerializerOptions { WriteIndented = true }));
        app.Shutdown(failure == null ? 0 : 1);
    }
}
