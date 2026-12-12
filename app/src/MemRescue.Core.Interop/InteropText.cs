using System.Globalization;
using System.Resources;

namespace MemRescue.Core.Interop;

/// <summary>
/// Textos visibles que produce la capa de interoperabilidad (etiquetas de estados, avisos de las
/// preferencias, errores de validación). Están en <c>Resources/InteropStrings.resx</c> (español, idioma
/// neutro) y <c>InteropStrings.en.resx</c> (inglés). El idioma no depende del hilo: lo fija la
/// aplicación con <see cref="Culture"/> al elegir el idioma de la interfaz; sin fijarlo se usa el
/// español, de modo que el resultado es el mismo en cualquier máquina (pruebas y registros).
/// </summary>
public static class InteropText
{
    private static readonly ResourceManager Resources =
        new("MemRescue.Core.Interop.Resources.InteropStrings", typeof(InteropText).Assembly);

    private static CultureInfo _culture = CultureInfo.InvariantCulture;

    /// <summary>Idioma de los textos (por defecto, el neutro: español).</summary>
    public static CultureInfo Culture
    {
        get => _culture;
        set => _culture = value ?? CultureInfo.InvariantCulture;
    }

    /// <summary>Texto de la clave en el idioma actual. Una clave inexistente se ve como <c>[[clave]]</c>.</summary>
    public static string Get(string key) => Resources.GetString(key, _culture) ?? "[[" + key + "]]";

    /// <summary>Texto con formato compuesto (<c>{0}</c>, <c>{1:N0}</c>...) con la referencia cultural del hilo para los números.</summary>
    public static string Format(string key, params object?[] args) =>
        string.Format(CultureInfo.CurrentCulture, Get(key), args);
}
