using System.IO;
using System.Windows;
using System.Windows.Controls;
using MemRescue.Core.Interop;

namespace MemRescue;

/// <summary>
/// Ventanas → Idioma, Tema y Mostrar pistas (ADR-043): se aplican al momento, sin reiniciar, y se guardan
/// en las preferencias del usuario. Los textos que compone el código se recomponen al cambiar de idioma;
/// las líneas ya escritas en el registro de actividad conservan el idioma con que se escribieron.
/// </summary>
public partial class MainWindow
{
    /// <summary>Nombre del producto (título de los cuadros de mensaje; no se traduce).</summary>
    internal const string AppName = "MemRescue";

    /// <summary>
    /// Marca con que la descripción del motor (redactada por el núcleo, en español) señala un padre cuyo
    /// identificador no se verificó. Es parte del protocolo con el motor, no un texto de la interfaz.
    /// </summary>
    private const string EngineUnverifiedMarker = "NO verificado";

    private IEnumerable<Border> HintBorders => [HintSectors, HintPartitions, HintFileSystem, HintRecover, HintChecks];

    /// <summary>Marca en los menús la preferencia en uso y muestra u oculta las pistas.</summary>
    private void SyncPreferenceMenus()
    {
        LanguageSystemMenuItem.IsChecked = _settings.Language == UiLanguage.System;
        LanguageSpanishMenuItem.IsChecked = _settings.Language == UiLanguage.Spanish;
        LanguageEnglishMenuItem.IsChecked = _settings.Language == UiLanguage.English;
        ThemeSystemMenuItem.IsChecked = _settings.Theme == UiTheme.System;
        ThemeLightMenuItem.IsChecked = _settings.Theme == UiTheme.Light;
        ThemeDarkMenuItem.IsChecked = _settings.Theme == UiTheme.Dark;
        HintsMenuItem.IsChecked = _settings.ShowHints;
        foreach (var hint in HintBorders)
        {
            hint.Visibility = _settings.ShowHints ? Visibility.Visible : Visibility.Collapsed;
        }
    }

    private void Language_Click(object sender, RoutedEventArgs e)
    {
        if (sender is MenuItem { Tag: string tag } && Enum.TryParse<UiLanguage>(tag, out var language))
        {
            SetLanguage(language);
        }
    }

    private void Theme_Click(object sender, RoutedEventArgs e)
    {
        if (sender is MenuItem { Tag: string tag } && Enum.TryParse<UiTheme>(tag, out var theme))
        {
            SetTheme(theme);
        }
    }

    private void Hints_Click(object sender, RoutedEventArgs e) => SetShowHints(HintsMenuItem.IsChecked);

    /// <summary>Cambia el idioma de la interfaz al momento y lo guarda.</summary>
    internal void SetLanguage(UiLanguage language)
    {
        SavePreferences(_settings with { Language = language });
        App.ApplyLanguage(language);
        Log(Loc.F("Log_LanguageChanged", Loc.T("Language_Name")));
    }

    /// <summary>Cambia el tema al momento y lo guarda.</summary>
    internal void SetTheme(UiTheme theme)
    {
        SavePreferences(_settings with { Theme = theme });
        App.ApplyTheme(theme);
        Log(Loc.F("Log_ThemeChanged", ThemeName(ThemeManager.Current)));
    }

    internal void SetShowHints(bool show) => SavePreferences(_settings with { ShowHints = show });

    private static string ThemeName(EffectiveTheme t) => t switch
    {
        EffectiveTheme.Dark => Loc.T("Theme_Name_Dark"),
        EffectiveTheme.HighContrast => Loc.T("Theme_Name_HighContrast"),
        _ => Loc.T("Theme_Name_Light"),
    };

    /// <summary>
    /// Guarda las preferencias (si no se puede, se avisa en el registro y la elección se mantiene durante
    /// la sesión) y actualiza los menús.
    /// </summary>
    private void SavePreferences(UserSettings settings)
    {
        _settings = settings;
        App.Settings = settings;
        try
        {
            _settingsStore.Save(settings);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or ArgumentException)
        {
            Log(Loc.F("Log_SettingsSaveFailed", ex.Message));
        }
        SyncPreferenceMenus();
    }

    /// <summary>Recompone los textos generados en código con el idioma nuevo.</summary>
    private void OnLanguageChanged(object? sender, EventArgs e)
    {
        EngineStatusText.Text = Loc.F("Status_Engine", Engine.EngineVersion, Engine.AbiVersion);
        StatusText.Text = Loc.T("Main_Status_Ready");
        BuildLegend();
        SourcesList.Items.Refresh();
        // Rehace las vistas del origen seleccionado (propiedades, visor, particiones, volúmenes encontrados,
        // sistema de archivos y recuperación) con los textos del idioma nuevo.
        SourcesList_SelectionChanged(SourcesList, null!);
        RelabelRecoverTree();
        Commands.Relabel();
    }

    /// <summary>El visor pinta en código los colores de estado: se recompone con la paleta del tema nuevo.</summary>
    private void OnThemeChanged(object? sender, EventArgs e)
    {
        BuildLegend();
        if (Selected is { } s)
        {
            _ = ShowSectorAsync(s.CurrentLba);
        }
    }
}
