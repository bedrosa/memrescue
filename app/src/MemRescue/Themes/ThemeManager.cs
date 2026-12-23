using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;
using System.Windows.Media;
using MemRescue.Core.Interop;
using Microsoft.Win32;

namespace MemRescue;

/// <summary>Tema que se está mostrando (resultado de la preferencia, el sistema y el alto contraste).</summary>
public enum EffectiveTheme
{
    Light,
    Dark,
    /// <summary>Tema de alto contraste de Windows: solo colores del sistema, sea cual sea la preferencia.</summary>
    HighContrast,
}

/// <summary>
/// Temas claro y oscuro propios (ADR-043). La paleta es el primer diccionario combinado de los recursos
/// de la aplicación (<c>Themes/Light.xaml</c> o <c>Themes/Dark.xaml</c>); las plantillas de
/// <c>Themes/Controls.xaml</c> la usan con DynamicResource, así que sustituirla cambia el tema sin
/// reiniciar. Con «sistema» se sigue el modo de aplicaciones de Windows y sus cambios; con un tema de
/// alto contraste activo se usan siempre los colores del sistema.
/// </summary>
public static class ThemeManager
{
    private const string PersonalizeKey = @"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

    /// <summary>Claves de color que define cada paleta (la prueba de temas exige todas en ambos).</summary>
    public static IReadOnlyList<string> BrushKeys { get; } =
    [
        "WindowBackgroundBrush", "WindowTextBrush", "PanelBrush", "BorderBrush", "MutedBrush", "HeadingBrush", "AccentBrush",
        "ControlBackgroundBrush", "ControlBorderBrush", "ButtonBackgroundBrush", "ButtonHoverBrush", "ButtonPressedBrush",
        "DisabledTextBrush", "MenuBackgroundBrush", "MenuHoverBrush", "PopupBackgroundBrush", "HeaderBackgroundBrush",
        "TabBackgroundBrush", "TabSelectedBrush", "SelectionBrush", "SelectionTextBrush", "ScrollThumbBrush", "ErrorTextBrush",
        "WarningBannerBackgroundBrush", "WarningBannerBorderBrush", "WarningBannerTextBrush",
        "DangerBannerBackgroundBrush", "DangerBannerBorderBrush", "DangerBannerTextBrush",
        "HintBackgroundBrush", "HintBorderBrush", "HintTextBrush",
        "StatusIntactBrush", "StatusUnverifiedBrush", "StatusDeletedBrush", "StatusPartialBrush", "StatusOverwrittenBrush",
        "StatusUnavailableBrush",
    ];

    private static UiTheme _preference = UiTheme.System;
    private static bool _watching;

    public static EffectiveTheme Current { get; private set; } = EffectiveTheme.Light;

    /// <summary><c>true</c> con el tema oscuro (para la paleta de estados de sector del visor).</summary>
    public static bool IsDark => Current == EffectiveTheme.Dark;

    /// <summary>Se lanza tras cambiar el tema efectivo (para recomponer lo que se pinta en código).</summary>
    public static event EventHandler? ThemeChanged;

    /// <summary>Lee el modo de aplicaciones de Windows (<c>AppsUseLightTheme</c>); claro si no se puede leer.</summary>
    public static bool SystemPrefersDark()
    {
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(PersonalizeKey, writable: false);
            return key?.GetValue("AppsUseLightTheme") is int v && v == 0;
        }
        catch (Exception ex) when (ex is System.Security.SecurityException or UnauthorizedAccessException or System.IO.IOException)
        {
            return false;
        }
    }

    /// <summary>Tema efectivo de una preferencia.</summary>
    public static EffectiveTheme Resolve(UiTheme preference, bool systemDark, bool highContrast) =>
        highContrast ? EffectiveTheme.HighContrast
        : preference switch
        {
            UiTheme.Light => EffectiveTheme.Light,
            UiTheme.Dark => EffectiveTheme.Dark,
            _ => systemDark ? EffectiveTheme.Dark : EffectiveTheme.Light,
        };

    /// <summary>Diccionario de paleta de un tema.</summary>
    public static ResourceDictionary PaletteFor(EffectiveTheme theme) => theme switch
    {
        EffectiveTheme.Dark => new ResourceDictionary { Source = new Uri("pack://application:,,,/MemRescue;component/Themes/Dark.xaml") },
        EffectiveTheme.HighContrast => HighContrastPalette(),
        _ => new ResourceDictionary { Source = new Uri("pack://application:,,,/MemRescue;component/Themes/Light.xaml") },
    };

    /// <summary>Aplica la preferencia a los recursos de la aplicación (y la recuerda para seguir al sistema).</summary>
    public static void Apply(UiTheme preference)
    {
        _preference = preference;
        if (!_watching)
        {
            _watching = true;
            SystemEvents.UserPreferenceChanged += (_, e) =>
            {
                if (e.Category is UserPreferenceCategory.General or UserPreferenceCategory.Color or UserPreferenceCategory.Accessibility)
                {
                    Application.Current?.Dispatcher.BeginInvoke(Refresh);
                }
            };
            SystemParameters.StaticPropertyChanged += (_, e) =>
            {
                if (e.PropertyName == nameof(SystemParameters.HighContrast))
                {
                    Application.Current?.Dispatcher.BeginInvoke(Refresh);
                }
            };
            EventManager.RegisterClassHandler(typeof(Window), FrameworkElement.LoadedEvent, new RoutedEventHandler((s, _) => ApplyTitleBar((Window)s)));
        }
        Refresh();
    }

    /// <summary>Vuelve a calcular el tema efectivo (cambio de preferencia, del sistema o de alto contraste).</summary>
    public static void Refresh()
    {
        var theme = Resolve(_preference, SystemPrefersDark(), SystemParameters.HighContrast);
        if (Application.Current is not { } app)
        {
            Current = theme;
            return;
        }
        var merged = app.Resources.MergedDictionaries;
        var palette = PaletteFor(theme);
        if (merged.Count == 0)
        {
            merged.Add(palette);
        }
        else
        {
            merged[0] = palette;
        }
        var changed = theme != Current;
        Current = theme;
        foreach (Window w in app.Windows)
        {
            ApplyTitleBar(w);
        }
        if (changed)
        {
            ThemeChanged?.Invoke(null, EventArgs.Empty);
        }
    }

    /// <summary>Paleta de alto contraste: todas las claves con colores del sistema (el texto distingue los estados).</summary>
    private static ResourceDictionary HighContrastPalette()
    {
        var d = new ResourceDictionary();
        void Set(Brush b, params string[] keys)
        {
            foreach (var k in keys)
            {
                d[k] = b;
            }
        }
        Set(SystemColors.WindowBrush, "WindowBackgroundBrush", "PanelBrush", "ControlBackgroundBrush", "MenuBackgroundBrush",
            "PopupBackgroundBrush", "HeaderBackgroundBrush", "TabBackgroundBrush", "TabSelectedBrush", "ButtonBackgroundBrush",
            "WarningBannerBackgroundBrush", "DangerBannerBackgroundBrush", "HintBackgroundBrush", "ScrollThumbBrush");
        Set(SystemColors.WindowTextBrush, "WindowTextBrush", "BorderBrush", "MutedBrush", "HeadingBrush", "AccentBrush",
            "ControlBorderBrush", "ErrorTextBrush", "WarningBannerBorderBrush", "WarningBannerTextBrush", "DangerBannerBorderBrush",
            "DangerBannerTextBrush", "HintBorderBrush", "HintTextBrush", "StatusIntactBrush", "StatusUnverifiedBrush",
            "StatusDeletedBrush", "StatusPartialBrush", "StatusOverwrittenBrush", "StatusUnavailableBrush");
        Set(SystemColors.HighlightBrush, "ButtonHoverBrush", "ButtonPressedBrush", "MenuHoverBrush", "SelectionBrush");
        Set(SystemColors.HighlightTextBrush, "SelectionTextBrush");
        Set(SystemColors.GrayTextBrush, "DisabledTextBrush");
        return d;
    }

    // ---------- Barra de título oscura (DWM) ----------

    private const int DwmUseImmersiveDarkMode = 20;

    [DllImport("dwmapi.dll", ExactSpelling = true)]
    private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref int value, int size);

    /// <summary>Barra de título oscura con el tema oscuro (Windows 10 20H1 o posterior; si no, se ignora).</summary>
    private static void ApplyTitleBar(Window w)
    {
        var hwnd = new WindowInteropHelper(w).Handle;
        if (hwnd == IntPtr.Zero)
        {
            return;
        }
        var dark = Current == EffectiveTheme.Dark ? 1 : 0;
        _ = DwmSetWindowAttribute(hwnd, DwmUseImmersiveDarkMode, ref dark, sizeof(int));
    }
}
