using System.ComponentModel;
using System.Globalization;
using System.Resources;
using System.Windows.Data;
using System.Windows.Markup;
using MemRescue.Core.Interop;

namespace MemRescue;

/// <summary>
/// Textos visibles de la interfaz. Están en <c>Resources/Strings.resx</c> (español, idioma neutro) y
/// <c>Resources/Strings.en.resx</c> (inglés); ninguna cadena visible se escribe en XAML ni en C#
/// (lo comprueba una prueba). El XAML usa <see cref="TrExtension"/> (<c>{l:Tr Clave}</c>), que se
/// enlaza al indizador y se actualiza al cambiar de idioma sin reiniciar; el código usa
/// <see cref="T"/> y <see cref="F"/> y vuelve a componer sus textos con <see cref="LanguageChanged"/>.
/// </summary>
public sealed class Loc : INotifyPropertyChanged
{
    private static readonly ResourceManager Resources = new("MemRescue.Resources.Strings", typeof(Loc).Assembly);

    /// <summary>Idiomas con recursos completos: el primero es el neutro (respaldo).</summary>
    public static IReadOnlyList<string> SupportedCultures { get; } = ["es", "en"];

    public static Loc Instance { get; } = new();

    private Loc()
    {
    }

    /// <summary>Idioma en uso (<c>es</c> o <c>en</c>).</summary>
    public static CultureInfo Culture { get; private set; } = CultureInfo.GetCultureInfo("es");

    public event PropertyChangedEventHandler? PropertyChanged;

    /// <summary>Se lanza tras cambiar el idioma (para recomponer los textos generados en código).</summary>
    public static event EventHandler? LanguageChanged;

    /// <summary>Texto de la clave para los enlaces de XAML (<c>[Clave]</c>).</summary>
    public string this[string key] => T(key);

    /// <summary>Texto de la clave en el idioma actual. Una clave inexistente se ve como <c>[[clave]]</c>.</summary>
    public static string T(string key) => Resources.GetString(key, Culture) ?? "[[" + key + "]]";

    /// <summary>Texto con formato compuesto; los números siguen la configuración regional del sistema.</summary>
    public static string F(string key, params object?[] args) => string.Format(CultureInfo.CurrentCulture, T(key), args);

    /// <summary>
    /// Idioma efectivo de una preferencia: el elegido o, con «sistema», el de la interfaz de Windows si
    /// es español o inglés; cualquier otro usa el español (idioma neutro de MemRescue).
    /// </summary>
    public static string Resolve(UiLanguage preference, CultureInfo systemUiCulture) => preference switch
    {
        UiLanguage.Spanish => "es",
        UiLanguage.English => "en",
        _ => SupportedCultures.Contains(systemUiCulture.TwoLetterISOLanguageName) ? systemUiCulture.TwoLetterISOLanguageName : "es",
    };

    /// <summary>Cultura de la interfaz de Windows al arrancar (antes de que MemRescue cambie la del hilo).</summary>
    public static CultureInfo SystemUiCulture { get; } = CultureInfo.CurrentUICulture;

    /// <summary>Aplica un idioma (<c>es</c> o <c>en</c>) a la interfaz, a la capa de interop y a los hilos nuevos.</summary>
    public static void Apply(string language)
    {
        var culture = CultureInfo.GetCultureInfo(SupportedCultures.Contains(language) ? language : "es");
        var changed = !culture.Equals(Culture);
        Culture = culture;
        InteropText.Culture = culture;
        CultureInfo.CurrentUICulture = culture;
        CultureInfo.DefaultThreadCurrentUICulture = culture;
        if (changed)
        {
            Instance.PropertyChanged?.Invoke(Instance, new PropertyChangedEventArgs(Binding.IndexerName));
            LanguageChanged?.Invoke(null, EventArgs.Empty);
        }
    }
}

/// <summary>
/// <c>{l:Tr Clave}</c>: texto de recursos enlazado al idioma actual (se actualiza sin reiniciar).
/// </summary>
[MarkupExtensionReturnType(typeof(object))]
public sealed class TrExtension : MarkupExtension
{
    public TrExtension()
    {
    }

    public TrExtension(string key) => Key = key;

    [ConstructorArgument("key")]
    public string Key { get; set; } = "";

    public override object ProvideValue(IServiceProvider serviceProvider) =>
        new Binding($"[{Key}]") { Source = Loc.Instance, Mode = BindingMode.OneWay }.ProvideValue(serviceProvider);
}
