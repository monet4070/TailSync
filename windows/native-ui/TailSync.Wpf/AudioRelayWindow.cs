using System.Windows;
using System.Windows.Controls;
using System.Windows.Threading;

namespace TailSync.Wpf;

internal sealed class AudioRelayWindow : MacWindow
{
    internal static AudioRelayWindow? Current { get; private set; }
    private readonly AudioRelayController _controller;
    private readonly AudioRelayView _view;
    private readonly DispatcherTimer _poll = new() { Interval = TimeSpan.FromMilliseconds(750) };
    private int _tick;
    internal AudioRelayView AudioView => _view;
    internal AudioRelayWindow(AudioRelayController? controller = null)
    {
        _controller = controller ?? new(); Title = Localizer.Choose("声音接力", "Audio Relay");
        var saved = _controller.Preview ? new AudioRelayPreferences() : AudioRelayPreferences.Load();
        Width = Math.Min(saved.Width, SystemParameters.WorkArea.Width); Height = Math.Min(saved.Height, SystemParameters.WorkArea.Height);
        MinWidth = 400; MinHeight = 440; WindowStartupLocation = WindowStartupLocation.CenterScreen;
        var root = new Grid(); root.RowDefinitions.Add(new() { Height = new(32) }); root.RowDefinitions.Add(new()); root.Children.Add(MakeTitleBar(Title));
        _view = new(_controller); var scroll = new ScrollViewer { Content = _view, HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled, VerticalScrollBarVisibility = ScrollBarVisibility.Auto }; Grid.SetRow(scroll, 1); root.Children.Add(scroll); Content = root;
        Loaded += async (_, _) => { _controller.RefreshOutputs(); await _controller.Refresh(); _poll.Start(); };
        _poll.Tick += async (_, _) => { if (IsVisible && WindowState != WindowState.Minimized) await _controller.Refresh(++_tick % 4 == 0); };
        Localizer.Changed += LocaleChanged;
        // Read the geometry before the HWND is destroyed: RestoreBounds can be
        // Rect.Empty in Closed, whose dimensions cannot be written as JSON.
        Closing += (_, _) => { if (!_controller.Preview) AudioRelayPreferences.Save(new(WindowState == WindowState.Normal ? ActualWidth : RestoreBounds.Width, WindowState == WindowState.Normal ? ActualHeight : RestoreBounds.Height, _controller.Volume)); };
        Closed += (_, _) => { _poll.Stop(); Localizer.Changed -= LocaleChanged; _controller.Dispose(); if (Current == this) Current = null; };
    }
    private void LocaleChanged(object? sender, EventArgs e) { Title = Localizer.Choose("声音接力", "Audio Relay"); _view.Apply(); }
    internal static AudioRelayWindow Open()
    {
        if (Current != null) { WindowActivation.Raise(Current); return Current; }
        var window = new AudioRelayWindow(); Current = window; window.Show(); WindowActivation.Raise(window); return window;
    }
}
