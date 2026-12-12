using System.Text.Json;
using System.Text.Json.Serialization;

namespace MemRescue.Core.Interop;

/// <summary>Preferencias persistentes del usuario.</summary>
public sealed record UserSettings
{
    /// <summary>Relleno de los sectores ilegibles.</summary>
    public FillPattern BadFill { get; init; } = FillPattern.DefaultBad;

    /// <summary>Relleno de los sectores saltados.</summary>
    public FillPattern SkipFill { get; init; } = FillPattern.DefaultSkip;

    /// <summary>Idioma de la interfaz (por defecto, el del sistema si es español o inglés).</summary>
    public UiLanguage Language { get; init; } = UiLanguage.System;

    /// <summary>Tema de la interfaz (por defecto, el claro u oscuro del sistema).</summary>
    public UiTheme Theme { get; init; } = UiTheme.System;

    /// <summary>Muestra las pistas breves para usuarios noveles en cada pestaña.</summary>
    public bool ShowHints { get; init; } = true;

    public static UserSettings Defaults { get; } = new();
}

/// <summary>Idioma elegido para la interfaz.</summary>
public enum UiLanguage
{
    /// <summary>El de la interfaz del sistema si es español o inglés; si no, español.</summary>
    System = 0,
    Spanish = 1,
    English = 2,
}

/// <summary>Tema elegido para la interfaz.</summary>
public enum UiTheme
{
    /// <summary>El modo de aplicaciones del sistema (claro u oscuro).</summary>
    System = 0,
    Light = 1,
    Dark = 2,
}

/// <summary>Códigos persistentes de <see cref="UiLanguage"/> y <see cref="UiTheme"/> (estables, no traducibles).</summary>
public static class UiPreferenceCodes
{
    public static string Code(this UiLanguage l) => l switch
    {
        UiLanguage.Spanish => "es",
        UiLanguage.English => "en",
        _ => "system",
    };

    public static string Code(this UiTheme t) => t switch
    {
        UiTheme.Light => "light",
        UiTheme.Dark => "dark",
        _ => "system",
    };

    public static bool TryParseLanguage(string? code, out UiLanguage language)
    {
        language = code?.Trim().ToLowerInvariant() switch
        {
            null or "" or "system" => UiLanguage.System,
            "es" => UiLanguage.Spanish,
            "en" => UiLanguage.English,
            _ => (UiLanguage)(-1),
        };
        if (Enum.IsDefined(language))
        {
            return true;
        }
        language = UiLanguage.System;
        return false;
    }

    public static bool TryParseTheme(string? code, out UiTheme theme)
    {
        theme = code?.Trim().ToLowerInvariant() switch
        {
            null or "" or "system" => UiTheme.System,
            "light" => UiTheme.Light,
            "dark" => UiTheme.Dark,
            _ => (UiTheme)(-1),
        };
        if (Enum.IsDefined(theme))
        {
            return true;
        }
        theme = UiTheme.System;
        return false;
    }
}

/// <summary>
/// Fichero de preferencias por usuario (JSON). Ubicación: <c>%APPDATA%\MemRescue\settings.json</c>, o el
/// directorio de la variable de entorno <see cref="DirectoryVariable"/> (las pruebas la usan para no
/// tocar nunca el perfil real). Nunca se escribe junto a las imágenes abiertas. Un fichero ausente, dañado
/// o con valores no admitidos se ignora: se usan los valores por defecto y no se sobrescribe hasta que el
/// usuario guarde.
/// </summary>
public sealed class SettingsStore(string path)
{
    /// <summary>Variable de entorno con el directorio de preferencias que sustituye al del perfil.</summary>
    public const string DirectoryVariable = "MEMRESCUE_SETTINGS_DIR";

    public const string FileName = "settings.json";

    /// <summary>Tamaño máximo admitido del fichero (evita leer ficheros desmesurados).</summary>
    public const int MaxFileBytes = 64 * 1024;

    private const int FormatVersion = 1;

    public string Path { get; } = System.IO.Path.GetFullPath(path);

    /// <summary>Almacén en la ubicación por defecto (o la de <see cref="DirectoryVariable"/>).</summary>
    public static SettingsStore ForCurrentUser() =>
        new(ResolvePath(Environment.GetEnvironmentVariable(DirectoryVariable),
            Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData)));

    /// <summary>Ruta del fichero: el directorio indicado por la variable si no está vacío; si no, el del perfil.</summary>
    public static string ResolvePath(string? overrideDirectory, string appData) =>
        string.IsNullOrWhiteSpace(overrideDirectory)
            ? System.IO.Path.Combine(appData, "MemRescue", FileName)
            : System.IO.Path.Combine(overrideDirectory, FileName);

    /// <summary>
    /// Lee las preferencias. Nunca lanza: si el fichero no existe devuelve los valores por defecto y
    /// <paramref name="warning"/> nulo; si está dañado o sus valores no son admisibles, los valores por
    /// defecto y el motivo en <paramref name="warning"/>.
    /// </summary>
    public UserSettings Load(out string? warning)
    {
        warning = null;
        try
        {
            if (!File.Exists(Path))
            {
                return UserSettings.Defaults;
            }
            var info = new FileInfo(Path);
            if (info.Length > MaxFileBytes)
            {
                warning = InteropText.Format("Settings_TooLarge", info.Length);
                return UserSettings.Defaults;
            }
            var dto = JsonSerializer.Deserialize(File.ReadAllText(Path), SettingsJsonContext.Default.SettingsDto);
            if (dto is null)
            {
                warning = InteropText.Get("Settings_Empty");
                return UserSettings.Defaults;
            }
            // Idioma, tema y pistas no dependen de los patrones: un valor desconocido usa el del sistema.
            var ui = UserSettings.Defaults;
            var uiIssues = new List<string>();
            if (UiPreferenceCodes.TryParseLanguage(dto.Language, out var language))
            {
                ui = ui with { Language = language };
            }
            else
            {
                uiIssues.Add(InteropText.Format("Settings_UnknownLanguage", dto.Language));
            }
            if (UiPreferenceCodes.TryParseTheme(dto.Theme, out var theme))
            {
                ui = ui with { Theme = theme };
            }
            else
            {
                uiIssues.Add(InteropText.Format("Settings_UnknownTheme", dto.Theme));
            }
            ui = ui with { ShowHints = dto.ShowHints ?? true };
            if (uiIssues.Count > 0)
            {
                warning = string.Join(" ", uiIssues);
            }
            if (!FillPattern.TryParse(dto.BadFill ?? FillPattern.DefaultBad.ToHex(), out var bad, out var parseError)
                || !FillPattern.TryParse(dto.SkipFill ?? FillPattern.DefaultSkip.ToHex(), out var skip, out parseError))
            {
                warning = Join(warning, InteropText.Format("Settings_InvalidPattern", parseError));
                return ui;
            }
            if (FillPattern.Validate(bad, skip) is { } invalid)
            {
                warning = Join(warning, InteropText.Format("Settings_RejectedPatterns", invalid));
                return ui;
            }
            return ui with { BadFill = bad, SkipFill = skip };
        }
        catch (Exception ex) when (ex is JsonException or IOException or UnauthorizedAccessException or NotSupportedException)
        {
            warning = InteropText.Format("Settings_Unreadable", ex.Message);
            return UserSettings.Defaults;
        }
    }

    private static string Join(string? first, string second) => first is null ? second : first + " " + second;

    /// <summary>
    /// Guarda las preferencias (escritura atómica: fichero temporal y sustitución). Lanza
    /// <see cref="ArgumentException"/> si los patrones no son admisibles.
    /// </summary>
    public void Save(UserSettings settings)
    {
        ArgumentNullException.ThrowIfNull(settings);
        if (FillPattern.Validate(settings.BadFill, settings.SkipFill) is { } invalid)
        {
            throw new ArgumentException(invalid, nameof(settings));
        }
        var dir = System.IO.Path.GetDirectoryName(Path)!;
        Directory.CreateDirectory(dir);
        var dto = new SettingsDto
        {
            Version = FormatVersion,
            BadFill = settings.BadFill.ToHex(),
            SkipFill = settings.SkipFill.ToHex(),
            Language = settings.Language.Code(),
            Theme = settings.Theme.Code(),
            ShowHints = settings.ShowHints,
        };
        var tmp = Path + ".tmp";
        File.WriteAllText(tmp, JsonSerializer.Serialize(dto, SettingsJsonContext.Default.SettingsDto));
        File.Move(tmp, Path, overwrite: true);
    }
}

/// <summary>Forma persistente: patrones como 8 dígitos hexadecimales (sin ambigüedad ASCII/hex).</summary>
internal sealed class SettingsDto
{
    [JsonPropertyName("version")]
    public int Version { get; set; }

    [JsonPropertyName("bad_fill")]
    public string? BadFill { get; set; }

    [JsonPropertyName("skip_fill")]
    public string? SkipFill { get; set; }

    [JsonPropertyName("language")]
    public string? Language { get; set; }

    [JsonPropertyName("theme")]
    public string? Theme { get; set; }

    [JsonPropertyName("show_hints")]
    public bool? ShowHints { get; set; }
}

[JsonSourceGenerationOptions(WriteIndented = true)]
[JsonSerializable(typeof(SettingsDto))]
internal sealed partial class SettingsJsonContext : JsonSerializerContext;
