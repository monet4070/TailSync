using System.Windows;
using System.Windows.Automation;
using System.Windows.Documents;
using System.Windows.Media;
using System.Windows.Shapes;
using Markdig.Extensions.Mathematics;
using Markdig.Helpers;
using Markdig.Parsers;
using WpfMath.Parsers;
using WpfMath.Rendering;
using XamlMath;
using ShapePath = System.Windows.Shapes.Path;

namespace TailSync.Wpf;

internal sealed class MarkdownMath
{
    private const int MaximumFormulaLength = 1024;
    private const int MaximumGroupDepth = 24;
    private int _remaining = 128;

    internal Inline Render(string formula, string source, bool display, double fontSize)
    {
        if (_remaining <= 0 || string.IsNullOrWhiteSpace(formula) || formula.Length > MaximumFormulaLength || !HasBoundedGroups(formula))
            return new Run(source);
        _remaining--;
        try
        {
            var parsed = WpfTeXFormulaParser.Instance.Parse(formula);
            var environment = WpfTeXEnvironment.Create(display ? TexStyle.Display : TexStyle.Text, scale: fontSize);
            var geometry = parsed.RenderToGeometry(environment, scale: fontSize);
            if (geometry.Bounds.IsEmpty) return new Run(source);
            geometry.Freeze();
            var shape = new ShapePath { Data = geometry, Stretch = Stretch.Uniform, MaxWidth = 640, MaxHeight = 320 };
            shape.SetResourceReference(Shape.FillProperty, "PrimaryBrush");
            AutomationProperties.SetName(shape, formula);
            return new InlineUIContainer(shape) { BaselineAlignment = BaselineAlignment.Center };
        }
        catch (Exception error) when (error is not OutOfMemoryException)
        {
            return new Run(source);
        }
    }

    private static bool HasBoundedGroups(string formula)
    {
        var depth = 0;
        var escaped = false;
        foreach (var character in formula)
        {
            if (escaped) { escaped = false; continue; }
            if (character == '\\') escaped = true;
            if (character == '{' && ++depth > MaximumGroupDepth) return false;
            if (character == '}' && --depth < 0) return false;
        }
        return depth == 0;
    }

    internal static string Source(MathInline math)
    {
        if (math.Delimiter == '\\')
            return math.DelimiterCount == 2 ? $@"\[{math.Content}\]" : $@"\({math.Content}\)";
        var delimiter = new string(math.Delimiter, math.DelimiterCount);
        return $"{delimiter}{math.Content}{delimiter}";
    }

    internal sealed class DelimiterParser : InlineParser
    {
        internal DelimiterParser() => OpeningCharacters = ['\\'];

        public override bool Match(InlineProcessor processor, ref StringSlice slice)
        {
            var candidate = slice;
            var opening = candidate.NextChar();
            var closing = opening switch { '(' => ')', '[' => ']', _ => '\0' };
            if (closing == '\0') return false;

            var current = candidate.NextChar();
            var start = candidate.Start;
            while (current != '\0' && candidate.Start - start <= MaximumFormulaLength)
            {
                if (opening == '(' && (current is '\n' or '\r')) return false;
                if (current == '\\')
                {
                    var following = candidate.PeekChar();
                    if (following == opening) return false;
                    if (following == closing && candidate.Start > start)
                    {
                        var content = new StringSlice(candidate.Text, start, candidate.Start - 1);
                        candidate.NextChar();
                        var span = new Markdig.Syntax.SourceSpan(processor.GetSourcePosition(slice.Start), processor.GetSourcePosition(candidate.Start));
                        processor.Inline = new MathInline { Span = span, Content = content, Delimiter = '\\', DelimiterCount = opening == '[' ? 2 : 1 };
                        candidate.NextChar();
                        slice = candidate;
                        return true;
                    }
                    if (following == '\\') candidate.NextChar();
                }
                current = candidate.NextChar();
            }
            return false;
        }
    }
}
