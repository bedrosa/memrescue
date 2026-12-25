using System.Globalization;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Media;
using Xunit;

namespace MemRescue.Core.Interop.Tests.Ui;

/// <summary>Estas pruebas cambian el idioma y el tema globales: se ejecutan solas, sin otras en paralelo.</summary>
[CollectionDefinition(Name, DisableParallelization = true)]
public sealed class WpfCollection
{
    public const string Name = "WPF";
}

/// <summary>
/// Carga cada ventana real de la aplicación en español e inglés y en tema claro y oscuro: ningún texto queda
/// sin traducir, el cambio de idioma y de tema se aplica al momento sin reiniciar y se guarda en las preferencias.
/// </summary>
[Collection(WpfCollection.Name)]
public sealed class WindowLocalizationTests : IDisposable
{
    private readonly string _dir = Path.Combine(Path.GetTempPath(), "memrescue-wpf-" + Guid.NewGuid().ToString("N"));

    public WindowLocalizationTests() => Directory.CreateDirectory(_dir);

    public void Dispose()
    {
        WpfHost.Run(() =>
        {
            Loc.Apply("es");
            ThemeManager.Apply(UiTheme.Light);
        });
        InteropText.Culture = CultureInfo.InvariantCulture;
        CultureInfo.DefaultThreadCurrentUICulture = null;
        try
        {
            Directory.Delete(_dir, recursive: true);
        }
        catch (IOException)
        {
        }
    }

    public static TheoryData<string, UiTheme> Combinations() => new()
    {
        { "es", UiTheme.Light }, { "es", UiTheme.Dark }, { "en", UiTheme.Light }, { "en", UiTheme.Dark },
    };

    private IEnumerable<Window> CreateWindows()
    {
        yield return new MainWindow();
        yield return new FillPatternsDialog(new UserSettings());
        yield return new InputNumberDialog(Loc.T("GoTo_SectorTitle"), Loc.T("GoTo_SectorPrompt"), 0, 1000, 5);
        yield return new ParentChainDialog(Path.Combine(_dir, "hijo.vhd"), [new ExternalHint("parent_name", "base.vhd")]);
        File.WriteAllBytes(Path.Combine(_dir, "v-f001.vmdk"), new byte[8 * 512]);
        var desc = Path.Combine(_dir, "v.vmdk");
        File.WriteAllText(desc, "# Disk DescriptorFile\nCID=1\nparentCID=ffffffff\ncreateType=\"twoGbMaxExtentFlat\"\n" +
            "RW 8 FLAT \"v-f001.vmdk\" 0\nRW 8 ZERO\nNOACCESS 8 FLAT \"otro.vmdk\" 0\n");
        yield return new VmdkExtentsDialog(desc, Engine.ListVmdkExtents(desc));
        yield return new RecoverConflictDialog(new RecoverQuestion(1, 2, Directory: false, Deleted: true, ExistingIsDirectory: false,
            ExistingSize: 100, NewSize: 200, Requested: "a.txt", Existing: Path.Combine(_dir, "a.txt")));
    }

    private static void ShowOffscreen(Window w)
    {
        w.WindowStartupLocation = WindowStartupLocation.Manual;
        w.Left = -30000;
        w.Top = -30000;
        w.ShowActivated = false;
        w.ShowInTaskbar = false;
        w.Show();
        w.UpdateLayout();
    }

    /// <summary>Textos visibles o accesibles del árbol lógico de una ventana.</summary>
    private static List<string> Texts(Window w)
    {
        var texts = new List<string> { w.Title };
        var pending = new Stack<object>([w]);
        while (pending.Count > 0)
        {
            var o = pending.Pop();
            if (o is DependencyObject d)
            {
                if (AutomationProperties.GetName(d) is { Length: > 0 } name)
                {
                    texts.Add(name);
                }
                foreach (var child in LogicalTreeHelper.GetChildren(d))
                {
                    pending.Push(child);
                }
            }
            switch (o)
            {
                case TextBlock t:
                    texts.Add(t.Text);
                    break;
                case HeaderedItemsControl { Header: string h }:
                    texts.Add(h);
                    break;
                case HeaderedContentControl { Header: string h }:
                    texts.Add(h);
                    break;
                case ContentControl { Content: string c }:
                    texts.Add(c);
                    break;
                case string s:
                    texts.Add(s);
                    break;
            }
            if (o is FrameworkElement { ToolTip: string tip })
            {
                texts.Add(tip);
            }
        }
        return texts.Where(t => t.Length > 0).ToList();
    }

    private static Color PaletteColor(EffectiveTheme theme, string key) =>
        ((SolidColorBrush)ThemeManager.PaletteFor(theme)[key]).Color;

    [Theory]
    [MemberData(nameof(Combinations))]
    public void EveryWindowLoadsTranslatedAndThemed(string language, UiTheme theme)
    {
        WpfHost.Run(() =>
        {
            Loc.Apply(language);
            ThemeManager.Apply(theme);
            var effective = theme == UiTheme.Dark ? EffectiveTheme.Dark : EffectiveTheme.Light;
            if (SystemParameters.HighContrast)
            {
                effective = EffectiveTheme.HighContrast;
            }
            Assert.Equal(effective, ThemeManager.Current);
            foreach (var w in CreateWindows())
            {
                try
                {
                    ShowOffscreen(w);
                    var texts = Texts(w);
                    Assert.True(texts.Count >= 3, $"{w.GetType().Name}: sin textos");
                    var missing = texts.Where(t => t.Contains("[[", StringComparison.Ordinal)).ToList();
                    Assert.True(missing.Count == 0, $"{w.GetType().Name} ({language}): claves sin texto: " + string.Join(" | ", missing));
                    if (effective != EffectiveTheme.HighContrast)
                    {
                        var bg = Assert.IsType<SolidColorBrush>(w.Background, exactMatch: false);
                        Assert.Equal(PaletteColor(effective, "WindowBackgroundBrush"), bg.Color);
                        var fg = Assert.IsType<SolidColorBrush>(w.Foreground, exactMatch: false);
                        Assert.Equal(PaletteColor(effective, "WindowTextBrush"), fg.Color);
                    }
                }
                finally
                {
                    w.Close();
                }
            }
        });
    }

    [Fact]
    public void LanguageAndThemeSwitchAtRuntimeAndArePersisted()
    {
        WpfHost.Run(() =>
        {
            Loc.Apply("es");
            ThemeManager.Apply(UiTheme.Light);
            var w = new MainWindow();
            try
            {
                ShowOffscreen(w);
                var spanish = Texts(w);
                Assert.Equal("Listo", w.StatusText.Text);

                w.SetLanguage(UiLanguage.English);
                w.UpdateLayout();
                Assert.Equal("en", Loc.Culture.Name);
                Assert.Equal("Ready", w.StatusText.Text);
                Assert.True(w.LanguageEnglishMenuItem.IsChecked);
                var english = Texts(w);
                Assert.DoesNotContain(english, t => t.Contains("[[", StringComparison.Ordinal));
                // La mayoría de los textos cambian; los que no, son nombres propios, números o siglas.
                var changed = spanish.Except(english, StringComparer.Ordinal).Count();
                Assert.True(changed > spanish.Count / 2, $"solo cambiaron {changed} de {spanish.Count} textos");
                // Los textos de la capa de interop siguen el mismo idioma.
                Assert.Equal("Ready", Loc.T("Main_Status_Ready"));
                Assert.Equal(InteropText.Get("Vfs_State_Parcial"), VfsDataState.Parcial.Label());
                Assert.Equal("en", InteropText.Culture.Name);

                w.SetTheme(UiTheme.Dark);
                if (!SystemParameters.HighContrast)
                {
                    Assert.Equal(EffectiveTheme.Dark, ThemeManager.Current);
                    Assert.Equal(PaletteColor(EffectiveTheme.Dark, "WindowBackgroundBrush"), ((SolidColorBrush)w.Background).Color);
                }

                w.SetShowHints(false);
                Assert.Equal(Visibility.Collapsed, w.HintSectors.Visibility);
                w.SetShowHints(true);
                Assert.Equal(Visibility.Visible, w.HintSectors.Visibility);

                var saved = new SettingsStore(Path.Combine(WpfHost.SettingsDirectory, SettingsStore.FileName)).Load(out var warning);
                Assert.Null(warning);
                Assert.Equal(UiLanguage.English, saved.Language);
                Assert.Equal(UiTheme.Dark, saved.Theme);
                Assert.True(saved.ShowHints);

                w.SetLanguage(UiLanguage.Spanish);
                Assert.Equal("Listo", w.StatusText.Text);
                w.SetTheme(UiTheme.System);
            }
            finally
            {
                w.Close();
            }
        });
    }

    [Theory]
    [InlineData(UiLanguage.System, "es-ES", "es")]
    [InlineData(UiLanguage.System, "es-MX", "es")]
    [InlineData(UiLanguage.System, "en-US", "en")]
    [InlineData(UiLanguage.System, "en-GB", "en")]
    [InlineData(UiLanguage.System, "fr-FR", "es")]
    [InlineData(UiLanguage.System, "de-DE", "es")]
    [InlineData(UiLanguage.Spanish, "en-US", "es")]
    [InlineData(UiLanguage.English, "es-ES", "en")]
    public void LanguageFollowsTheSystemUnlessChosen(UiLanguage preference, string system, string expected) =>
        Assert.Equal(expected, Loc.Resolve(preference, CultureInfo.GetCultureInfo(system)));

    [Theory]
    [InlineData(UiTheme.System, false, false, EffectiveTheme.Light)]
    [InlineData(UiTheme.System, true, false, EffectiveTheme.Dark)]
    [InlineData(UiTheme.Light, true, false, EffectiveTheme.Light)]
    [InlineData(UiTheme.Dark, false, false, EffectiveTheme.Dark)]
    [InlineData(UiTheme.Dark, true, true, EffectiveTheme.HighContrast)]
    [InlineData(UiTheme.Light, false, true, EffectiveTheme.HighContrast)]
    public void ThemeFollowsTheSystemUnlessChosenAndYieldsToHighContrast(UiTheme preference, bool systemDark, bool highContrast, EffectiveTheme expected) =>
        Assert.Equal(expected, ThemeManager.Resolve(preference, systemDark, highContrast));

    [Fact]
    public void EveryThemeBrushExistsInEveryPalette()
    {
        WpfHost.Run(() =>
        {
            foreach (var theme in Enum.GetValues<EffectiveTheme>())
            {
                var palette = ThemeManager.PaletteFor(theme);
                foreach (var key in ThemeManager.BrushKeys)
                {
                    Assert.True(palette.Contains(key), $"{theme}: falta {key}");
                    Assert.IsType<SolidColorBrush>(palette[key], exactMatch: false);
                }
            }
        });
    }
}
