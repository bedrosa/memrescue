using System.Globalization;
using System.Xml.Linq;
using Xunit;

namespace MemRescue.Core.Interop.Tests.Ui;

/// <summary>
/// Contraste de los temas claro y oscuro calculado con la fórmula de WCAG 2.x: los textos y los colores de
/// estado (íntegro, no verificable, borrado, parcial, sobrescrito, no disponible) se leen sobre sus fondos y
/// los estados se distinguen entre sí en los dos temas.
/// </summary>
public sealed class ThemeContrastTests
{
    public static TheoryData<string> Themes() => new("Light", "Dark");

    private static Dictionary<string, (double R, double G, double B)> Palette(string theme)
    {
        var path = Path.Combine(SourceTree.AppSource, "Themes", theme + ".xaml");
        XNamespace x = "http://schemas.microsoft.com/winfx/2006/xaml";
        var colors = new Dictionary<string, (double, double, double)>(StringComparer.Ordinal);
        foreach (var el in XDocument.Load(path).Descendants().Where(e => e.Name.LocalName == "SolidColorBrush"))
        {
            if ((string?)el.Attribute(x + "Key") is { } key && !key.StartsWith('{') && (string?)el.Attribute("Color") is { } c)
            {
                colors[key] = Parse(c);
            }
        }
        return colors;
    }

    private static (double R, double G, double B) Parse(string hex)
    {
        Assert.Matches("^#([0-9A-Fa-f]{6}|FF[0-9A-Fa-f]{6})$", hex);
        var v = hex.Length == 9 ? hex[3..] : hex[1..];
        return (Channel(v, 0), Channel(v, 2), Channel(v, 4));
    }

    private static double Channel(string v, int at) => int.Parse(v.AsSpan(at, 2), NumberStyles.HexNumber, CultureInfo.InvariantCulture) / 255.0;

    /// <summary>Luminancia relativa de WCAG.</summary>
    private static double Luminance((double R, double G, double B) c)
    {
        static double Lin(double v) => v <= 0.04045 ? v / 12.92 : Math.Pow((v + 0.055) / 1.055, 2.4);
        return 0.2126 * Lin(c.R) + 0.7152 * Lin(c.G) + 0.0722 * Lin(c.B);
    }

    public static double Contrast((double R, double G, double B) a, (double R, double G, double B) b)
    {
        var (la, lb) = (Luminance(a), Luminance(b));
        return (Math.Max(la, lb) + 0.05) / (Math.Min(la, lb) + 0.05);
    }

    /// <summary>Diferencia de color CIE76 (distancia en CIELAB) para comprobar que dos estados no se confunden.</summary>
    private static double DeltaE((double R, double G, double B) a, (double R, double G, double B) b)
    {
        var (l1, a1, b1) = Lab(a);
        var (l2, a2, b2) = Lab(b);
        return Math.Sqrt((l1 - l2) * (l1 - l2) + (a1 - a2) * (a1 - a2) + (b1 - b2) * (b1 - b2));
    }

    private static (double L, double A, double B) Lab((double R, double G, double B) c)
    {
        static double Lin(double v) => v <= 0.04045 ? v / 12.92 : Math.Pow((v + 0.055) / 1.055, 2.4);
        var (r, g, b) = (Lin(c.R), Lin(c.G), Lin(c.B));
        var x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
        var y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        var z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
        static double F(double t) => t > 0.008856 ? Math.Cbrt(t) : 7.787 * t + 16.0 / 116;
        return (116 * F(y) - 16, 500 * (F(x) - F(y)), 200 * (F(y) - F(z)));
    }

    private static readonly string[] Statuses =
        ["StatusIntactBrush", "StatusUnverifiedBrush", "StatusDeletedBrush", "StatusPartialBrush", "StatusOverwrittenBrush", "StatusUnavailableBrush"];

    [Theory]
    [MemberData(nameof(Themes))]
    public void BothThemesDefineTheSameBrushes(string theme)
    {
        var keys = Palette(theme).Keys.Order(StringComparer.Ordinal).ToList();
        var other = Palette(theme == "Light" ? "Dark" : "Light").Keys.Order(StringComparer.Ordinal).ToList();
        Assert.Equal(other, keys);
        Assert.All(Statuses, s => Assert.Contains(s, keys));
    }

    [Theory]
    [MemberData(nameof(Themes))]
    public void TextReachesWcagAaOnItsBackgrounds(string theme)
    {
        var p = Palette(theme);
        (string Fore, string Back)[] pairs =
        [
            ("WindowTextBrush", "WindowBackgroundBrush"), ("WindowTextBrush", "ControlBackgroundBrush"), ("WindowTextBrush", "PanelBrush"),
            ("WindowTextBrush", "ButtonBackgroundBrush"), ("WindowTextBrush", "MenuBackgroundBrush"), ("WindowTextBrush", "PopupBackgroundBrush"),
            ("WindowTextBrush", "HeaderBackgroundBrush"), ("WindowTextBrush", "TabSelectedBrush"), ("WindowTextBrush", "MenuHoverBrush"),
            ("MutedBrush", "WindowBackgroundBrush"), ("MutedBrush", "ControlBackgroundBrush"), ("MutedBrush", "PanelBrush"),
            ("SelectionTextBrush", "SelectionBrush"), ("ErrorTextBrush", "WindowBackgroundBrush"), ("ErrorTextBrush", "ControlBackgroundBrush"),
            ("HeadingBrush", "WindowBackgroundBrush"),
            ("WarningBannerTextBrush", "WarningBannerBackgroundBrush"), ("DangerBannerTextBrush", "DangerBannerBackgroundBrush"),
            ("HintTextBrush", "HintBackgroundBrush"),
        ];
        foreach (var (fore, back) in pairs)
        {
            var ratio = Contrast(p[fore], p[back]);
            Assert.True(ratio >= 4.5, $"{theme}: {fore} sobre {back} = {ratio:0.00}:1 (< 4,5:1)");
        }
        // El texto deshabilitado no está obligado por WCAG, pero debe seguir leyéndose.
        Assert.True(Contrast(p["DisabledTextBrush"], p["WindowBackgroundBrush"]) >= 3.0);
    }

    [Theory]
    [MemberData(nameof(Themes))]
    public void StatusColoursAreReadableAndDistinguishable(string theme)
    {
        var p = Palette(theme);
        foreach (var s in Statuses)
        {
            foreach (var back in new[] { "WindowBackgroundBrush", "ControlBackgroundBrush", "PanelBrush" })
            {
                var ratio = Contrast(p[s], p[back]);
                Assert.True(ratio >= 4.5, $"{theme}: {s} sobre {back} = {ratio:0.00}:1 (< 4,5:1)");
            }
        }
        for (var i = 0; i < Statuses.Length; i++)
        {
            for (var j = i + 1; j < Statuses.Length; j++)
            {
                var d = DeltaE(p[Statuses[i]], p[Statuses[j]]);
                Assert.True(d >= 20, $"{theme}: {Statuses[i]} y {Statuses[j]} se parecen demasiado (ΔE = {d:0.0})");
            }
        }
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void SectorStatePaletteKeepsAaaContrastInBothThemes(bool dark)
    {
        foreach (var state in SectorStatePalette.AllStates)
        {
            var (bg, fg, _) = SectorStatePalette.For(state, dark);
            var ratio = Contrast(Rgb(fg), Rgb(bg));
            Assert.True(ratio >= 7.0, $"{state} ({(dark ? "oscuro" : "claro")}): {ratio:0.00}:1");
        }
    }

    private static (double R, double G, double B) Rgb(uint argb) =>
        (((argb >> 16) & 0xFF) / 255.0, ((argb >> 8) & 0xFF) / 255.0, (argb & 0xFF) / 255.0);
}
