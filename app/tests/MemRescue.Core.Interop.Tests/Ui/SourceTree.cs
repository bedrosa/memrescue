using System.Text;
using System.Xml.Linq;

namespace MemRescue.Core.Interop.Tests.Ui;

/// <summary>Acceso a las fuentes y recursos de la aplicación desde las pruebas (sin compilar nada).</summary>
internal static class SourceTree
{
    public static string RepoRoot { get; } = FindRoot();

    public static string AppSource => Path.Combine(RepoRoot, "app", "src", "MemRescue");

    public static string InteropSource => Path.Combine(RepoRoot, "app", "src", "MemRescue.Core.Interop");

    /// <summary>Pares de recursos (neutro en español, inglés) de la aplicación y de la capa de interop.</summary>
    public static IReadOnlyList<(string Name, string Neutral, string English)> ResourcePairs { get; } =
    [
        ("app", Path.Combine(AppSource, "Resources", "Strings.resx"), Path.Combine(AppSource, "Resources", "Strings.en.resx")),
        ("interop", Path.Combine(InteropSource, "Resources", "InteropStrings.resx"), Path.Combine(InteropSource, "Resources", "InteropStrings.en.resx")),
    ];

    private static string FindRoot()
    {
        var d = new DirectoryInfo(AppContext.BaseDirectory);
        while (d is not null && !File.Exists(Path.Combine(d.FullName, "global.json")))
        {
            d = d.Parent;
        }
        return d?.FullName ?? throw new InvalidOperationException("No se encontró la raíz del repositorio.");
    }

    /// <summary>Claves y valores de un .resx, en orden.</summary>
    public static IReadOnlyList<KeyValuePair<string, string>> ReadResx(string path) =>
        XDocument.Load(path).Root!.Elements("data")
            .Select(d => new KeyValuePair<string, string>((string)d.Attribute("name")!, (string?)d.Element("value") ?? ""))
            .ToList();

    /// <summary>Ficheros fuente de un proyecto, sin las carpetas de compilación.</summary>
    public static IEnumerable<string> SourceFiles(string project, string pattern) =>
        Directory.EnumerateFiles(project, pattern, SearchOption.AllDirectories)
            .Where(f => !f.Split(Path.DirectorySeparatorChar).Any(p => p is "obj" or "bin"))
            .Order(StringComparer.Ordinal);

    /// <summary>
    /// Literales de cadena de un fichero C#, sin comentarios. En las cadenas interpoladas, cada hueco
    /// <c>{...}</c> se sustituye por <c>\0</c> y los literales anidados en los huecos se devuelven aparte.
    /// </summary>
    public static IEnumerable<(int Line, string Text)> CSharpLiterals(string source)
    {
        var line = 1;
        var i = 0;
        var n = source.Length;
        while (i < n)
        {
            var c = source[i];
            if (c == '\n')
            {
                line++;
                i++;
                continue;
            }
            if (c == '/' && i + 1 < n && source[i + 1] == '/')
            {
                while (i < n && source[i] != '\n')
                {
                    i++;
                }
                continue;
            }
            if (c == '/' && i + 1 < n && source[i + 1] == '*')
            {
                var end = source.IndexOf("*/", i + 2, StringComparison.Ordinal);
                var stop = end < 0 ? n : end + 2;
                line += source.AsSpan(i, stop - i).Count('\n');
                i = stop;
                continue;
            }
            if (c == '\'')
            {
                i = SkipChar(source, i);
                continue;
            }
            var start = i;
            var verbatim = false;
            var interpolated = false;
            while (i < n && (source[i] == '$' || source[i] == '@'))
            {
                verbatim |= source[i] == '@';
                interpolated |= source[i] == '$';
                i++;
            }
            if (i >= n || source[i] != '"')
            {
                i = start + 1;
                continue;
            }
            var quotes = 0;
            while (i + quotes < n && source[i + quotes] == '"')
            {
                quotes++;
            }
            var raw = quotes >= 3;
            if (!raw && quotes == 2)
            {
                i += 2; // cadena vacía
                continue;
            }
            i += raw ? quotes : 1;
            var startLine = line;
            var text = new StringBuilder();
            var nested = new List<(int, string)>();
            while (i < n)
            {
                var ch = source[i];
                if (ch == '\n')
                {
                    line++;
                }
                if (raw && string.CompareOrdinal(source, i, new string('"', quotes), 0, quotes) == 0)
                {
                    i += quotes;
                    break;
                }
                if (interpolated && ch == '{')
                {
                    if (i + 1 < n && source[i + 1] == '{')
                    {
                        text.Append('{');
                        i += 2;
                        continue;
                    }
                    text.Append('\0');
                    i = SkipHole(source, i + 1, nested, ref line);
                    continue;
                }
                if (interpolated && ch == '}' && i + 1 < n && source[i + 1] == '}')
                {
                    text.Append('}');
                    i += 2;
                    continue;
                }
                if (!raw && !verbatim && ch == '\\')
                {
                    text.Append(source, i, Math.Min(2, n - i));
                    i += 2;
                    continue;
                }
                if (!raw && verbatim && ch == '"' && i + 1 < n && source[i + 1] == '"')
                {
                    text.Append('"');
                    i += 2;
                    continue;
                }
                if (!raw && ch == '"')
                {
                    i++;
                    break;
                }
                text.Append(ch);
                i++;
            }
            yield return (startLine, text.ToString());
            foreach (var x in nested)
            {
                yield return x;
            }
        }
    }

    private static int SkipChar(string s, int i)
    {
        // 'x', '\n', '\'', '\u0000'
        var j = i + 1;
        if (j < s.Length && s[j] == '\\')
        {
            j += 2;
        }
        else
        {
            j++;
        }
        while (j < s.Length && s[j] != '\'' && s[j] != '\n')
        {
            j++;
        }
        return j + 1;
    }

    /// <summary>Salta un hueco de interpolación (hasta su llave de cierre) y recoge sus literales simples.</summary>
    private static int SkipHole(string s, int i, List<(int, string)> nested, ref int line)
    {
        var depth = 1;
        while (i < s.Length)
        {
            var ch = s[i];
            if (ch == '\n')
            {
                line++;
            }
            if (ch == '{')
            {
                depth++;
            }
            else if (ch == '}' && --depth == 0)
            {
                return i + 1;
            }
            else if (ch == '"')
            {
                var j = i + 1;
                var sb = new StringBuilder();
                while (j < s.Length && s[j] != '"')
                {
                    if (s[j] == '\\' && j + 1 < s.Length)
                    {
                        sb.Append(s, j, 2);
                        j += 2;
                        continue;
                    }
                    sb.Append(s[j]);
                    j++;
                }
                nested.Add((line, sb.ToString()));
                i = j + 1;
                continue;
            }
            else if (ch == '\'')
            {
                i = SkipChar(s, i);
                continue;
            }
            i++;
        }
        return i;
    }
}
