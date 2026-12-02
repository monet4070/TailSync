using System.Windows;
using System.Windows.Media;

namespace TailSync.Wpf;

internal static class AudioRelayPalette
{
    internal static void Apply(ResourceDictionary resources)
    {
        var canvas = Resolve("Canvas", Colors.White);
        var surface = Resolve("Surface", canvas);
        var primary = Readable(Resolve("Primary", surface), surface, 7);
        var input = Blend(surface, primary, .065);
        var secondary = Readable(Resolve("Secondary", surface), surface, 4.8);
        var outline = Readable(Resolve("StrongBorder", surface), input, 3.1);
        var accent = Resolve("Accent", surface);
        var onAccent = Resolve("OnAccent", accent);
        if (Contrast(onAccent, accent) < 4.5)
            onAccent = Contrast(Colors.White, accent) >= Contrast(Colors.Black, accent) ? Colors.White : Colors.Black;
        accent = Readable(accent, onAccent, 4.8);
        foreach (var (name, color) in new[] {
            ("Primary", primary), ("Secondary", secondary), ("Tertiary", secondary),
            ("Input", input), ("Border", outline), ("StrongBorder", outline), ("Accent", accent), ("OnAccent", onAccent),
            ("AccentHover", Readable(Resolve("AccentHover", surface), onAccent, 4.8)),
            ("Positive", Readable(Resolve("Positive", surface), surface, 4.8)),
            ("Warning", Readable(Resolve("Warning", surface), surface, 4.8)) })
            resources[name + "Brush"] = new SolidColorBrush(color);
    }

    private static Color Resolve(string key, Color background)
    {
        if (Ui.Brush(key) is not SolidColorBrush brush) return background;
        return Blend(background, brush.Color, brush.Opacity * brush.Color.A / 255d);
    }

    private static Color Blend(Color background, Color foreground, double amount)
        => Color.FromRgb((byte)Math.Round(background.R + (foreground.R - background.R) * amount),
            (byte)Math.Round(background.G + (foreground.G - background.G) * amount),
            (byte)Math.Round(background.B + (foreground.B - background.B) * amount));

    private static Color Readable(Color foreground, Color background, double minimum)
    {
        if (Contrast(foreground, background) >= minimum) return foreground;
        var target = Contrast(Colors.Black, background) >= Contrast(Colors.White, background) ? Colors.Black : Colors.White;
        for (var step = 1; step <= 100; step++) {
            var candidate = Blend(foreground, target, step / 100d);
            if (Contrast(candidate, background) >= minimum) return candidate;
        }
        return target;
    }

    internal static double Contrast(Color first, Color second)
    {
        static double Linear(byte value) { var channel = value / 255d; return channel <= .04045 ? channel / 12.92 : Math.Pow((channel + .055) / 1.055, 2.4); }
        static double Luminance(Color color) => .2126 * Linear(color.R) + .7152 * Linear(color.G) + .0722 * Linear(color.B);
        var firstLight = Luminance(first); var secondLight = Luminance(second);
        return (Math.Max(firstLight, secondLight) + .05) / (Math.Min(firstLight, secondLight) + .05);
    }
}
