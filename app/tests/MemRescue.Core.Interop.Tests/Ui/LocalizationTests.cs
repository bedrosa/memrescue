using System.Globalization;
using System.Text.RegularExpressions;
using System.Xml.Linq;
using Xunit;

namespace MemRescue.Core.Interop.Tests.Ui;

/// <summary>
/// Recursos de idioma: mismas claves en español e inglés, ningún texto vacío, los mismos huecos de formato,
/// toda clave usada existe y toda clave existente se usa, y ningún texto visible está escrito a mano en
/// XAML o C# fuera de los recursos.
/// </summary>
public sealed partial class LocalizationTests
{
    public static TheoryData<string> Pairs() => new(SourceTree.ResourcePairs.Select(p => p.Name));

    private static (IReadOnlyList<KeyValuePair<string, string>> Neutral, IReadOnlyList<KeyValuePair<string, string>> English) Load(string name)
    {
        var p = SourceTree.ResourcePairs.Single(x => x.Name == name);
        return (SourceTree.ReadResx(p.Neutral), SourceTree.ReadResx(p.English));
    }

    [Theory]
    [MemberData(nameof(Pairs))]
    public void SpanishAndEnglishHaveTheSameKeysAndNoEmptyText(string pair)
    {
        var (es, en) = Load(pair);
        Assert.NotEmpty(es);
        Assert.Equal(es.Count, es.Select(k => k.Key).Distinct(StringComparer.Ordinal).Count());
        Assert.Equal(en.Count, en.Select(k => k.Key).Distinct(StringComparer.Ordinal).Count());
        var missingInEnglish = es.Select(k => k.Key).Except(en.Select(k => k.Key), StringComparer.Ordinal).ToList();
        var missingInSpanish = en.Select(k => k.Key).Except(es.Select(k => k.Key), StringComparer.Ordinal).ToList();
        Assert.True(missingInEnglish.Count == 0, "Sin traducción al inglés: " + string.Join(", ", missingInEnglish));
        Assert.True(missingInSpanish.Count == 0, "Solo en inglés: " + string.Join(", ", missingInSpanish));
        var empty = es.Concat(en).Where(k => string.IsNullOrWhiteSpace(k.Value)).Select(k => k.Key).ToList();
        Assert.True(empty.Count == 0, "Textos vacíos: " + string.Join(", ", empty));
    }

    [Theory]
    [MemberData(nameof(Pairs))]
    public void TranslationsKeepTheSameFormatPlaceholders(string pair)
    {
        var (es, en) = Load(pair);
        var english = en.ToDictionary(k => k.Key, k => k.Value, StringComparer.Ordinal);
        foreach (var (key, value) in es)
        {
            var a = Placeholders(value);
            var b = Placeholders(english[key]);
            Assert.True(a.SetEquals(b), $"{key}: huecos distintos ({string.Join(",", a)} / {string.Join(",", b)})");
            // Ambos textos deben ser formatos válidos con tantos argumentos como huecos.
            var args = Enumerable.Range(0, a.Count == 0 ? 0 : a.Max() + 1).Select(_ => (object)12345UL).ToArray();
            if (args.Length > 0)
            {
                _ = string.Format(CultureInfo.InvariantCulture, value, args);
                _ = string.Format(CultureInfo.InvariantCulture, english[key], args);
            }
        }
    }

    private static HashSet<int> Placeholders(string s) =>
        PlaceholderRegex().Matches(s.Replace("{{", "", StringComparison.Ordinal).Replace("}}", "", StringComparison.Ordinal))
            .Select(m => int.Parse(m.Groups[1].Value, CultureInfo.InvariantCulture)).ToHashSet();

    [GeneratedRegex(@"\{(\d+)(?:[,:][^}]*)?\}")]
    private static partial Regex PlaceholderRegex();

    /// <summary>Claves citadas en las fuentes: <c>{l:Tr Clave}</c> en XAML y literales con forma de clave en C#.</summary>
    private static HashSet<string> CitedKeys(string project)
    {
        var cited = new HashSet<string>(StringComparer.Ordinal);
        foreach (var f in SourceTree.SourceFiles(project, "*.xaml"))
        {
            foreach (Match m in XamlKeyRegex().Matches(File.ReadAllText(f)))
            {
                cited.Add(m.Groups[1].Value);
            }
        }
        foreach (var f in SourceTree.SourceFiles(project, "*.cs"))
        {
            foreach (var (_, text) in SourceTree.CSharpLiterals(File.ReadAllText(f)))
            {
                if (KeyRegex().IsMatch(text))
                {
                    cited.Add(text);
                }
            }
        }
        return cited;
    }

    [GeneratedRegex(@"\{l:Tr\s+(\w+)\s*\}")]
    private static partial Regex XamlKeyRegex();

    [GeneratedRegex(@"^[A-Z][a-z][A-Za-z0-9]*_[A-Za-z0-9_]+$")]
    private static partial Regex KeyRegex();

    [Theory]
    [InlineData("app")]
    [InlineData("interop")]
    public void EveryCitedKeyExistsAndEveryKeyIsCited(string pair)
    {
        var project = pair == "app" ? SourceTree.AppSource : SourceTree.InteropSource;
        var keys = Load(pair).Neutral.Select(k => k.Key).ToHashSet(StringComparer.Ordinal);
        var cited = CitedKeys(project);
        // En la aplicación también se usan claves de la capa de interop (y al revés no).
        var known = pair == "app" ? keys.Concat(Load("interop").Neutral.Select(k => k.Key)).ToHashSet(StringComparer.Ordinal) : keys;
        // Literales con forma de clave que no son claves de recursos (identificadores de UI Automation, etc.).
        var missing = cited.Where(k => !known.Contains(k) && !NotResourceKeys.Contains(k)).Order(StringComparer.Ordinal).ToList();
        Assert.True(missing.Count == 0, "Claves citadas que no existen: " + string.Join(", ", missing));
        var unused = keys.Where(k => !cited.Contains(k)).Order(StringComparer.Ordinal).ToList();
        if (pair == "interop")
        {
            // La aplicación también usa textos de la capa de interop.
            var app = CitedKeys(SourceTree.AppSource);
            unused = unused.Where(k => !app.Contains(k)).ToList();
        }
        Assert.True(unused.Count == 0, "Claves sin usar: " + string.Join(", ", unused));
    }

    private static readonly HashSet<string> NotResourceKeys = new(StringComparer.Ordinal);

    // ---- Textos escritos a mano ----

    /// <summary>Atributos XAML cuyo valor se ve en pantalla o lo lee un lector de pantalla.</summary>
    private static readonly HashSet<string> VisibleAttributes = new(StringComparer.Ordinal)
    {
        "Title", "Text", "Content", "Header", "ToolTip", "InputGestureText", "AutomationProperties.Name", "AutomationProperties.HelpText",
    };

    /// <summary>
    /// Valores que no se traducen: el nombre del producto, nombres de algoritmos, atajos de teclado, el hito
    /// previsto de un menú aún no disponible y los textos sin letras (números, flechas).
    /// </summary>
    [GeneratedRegex(@"^(MemRescue|CRC-32|MD5|SHA-1|SHA-256|\(M\d+\)|((Ctrl|Alt|Shift)\+)+[A-Z0-9]+|[^\p{L}]*)$")]
    private static partial Regex XamlAllowed();

    public static TheoryData<string> XamlFiles() =>
        new(SourceTree.SourceFiles(SourceTree.AppSource, "*.xaml").Select(f => Path.GetRelativePath(SourceTree.AppSource, f)));

    [Theory]
    [MemberData(nameof(XamlFiles))]
    public void XamlHasNoHardCodedVisibleText(string file)
    {
        var doc = XDocument.Load(Path.Combine(SourceTree.AppSource, file), LoadOptions.SetLineInfo);
        var bad = new List<string>();
        foreach (var el in doc.Descendants())
        {
            foreach (var a in el.Attributes())
            {
                if (VisibleAttributes.Contains(a.Name.LocalName) && !a.Value.StartsWith('{') && !XamlAllowed().IsMatch(a.Value))
                {
                    bad.Add($"{((System.Xml.IXmlLineInfo)a).LineNumber}: {a.Name.LocalName}=\"{a.Value}\"");
                }
            }
            foreach (var t in el.Nodes().OfType<XText>().Where(t => t.NodeType == System.Xml.XmlNodeType.Text))
            {
                if (t.Value.Trim() is { Length: > 0 } v && !XamlAllowed().IsMatch(v))
                {
                    bad.Add($"{((System.Xml.IXmlLineInfo)t).LineNumber}: «{v}»");
                }
            }
        }
        Assert.True(bad.Count == 0, $"{file}: textos fuera de los recursos:\n" + string.Join("\n", bad));
    }

    /// <summary>
    /// Literales C# admitidos aunque contengan letras: códigos estables de la interfaz con el motor o del formato
    /// de preferencias (no se muestran traducidos), nombres propios y rutas técnicas.
    /// </summary>
    private static readonly HashSet<(string File, string Text)> CSharpAllowed =
    [
        // Códigos estables de estado y categoría del árbol virtual (Code()); la etiqueta visible es Label().
        ("Vfs.cs", "vivo"), ("Vfs.cs", "borrado"), ("Vfs.cs", "huérfano"), ("Vfs.cs", "metadatos"), ("Vfs.cs", "encontrado"),
        ("Vfs.cs", "parcial"), ("Vfs.cs", "sobrescrito"), ("Vfs.cs", "cifrado"),
        // Nombre propio de un esquema de particiones (igual en todos los idiomas).
        ("Partitions.cs", "Apple Partition Map (APM)"),
        // Marca que el motor escribe en la descripción de un origen no verificado (se compara, no se muestra).
        ("MainWindow.Preferences.cs", "NO verificado"),
        // Formato de fecha ISO de la lista de ficheros.
        ("MainWindow.FileSystem.cs", "yyyy-MM-dd HH:mm:ss"),
        // Códigos del tema en el fichero de preferencias.
        ("UserSettings.cs", "light"), ("UserSettings.cs", "dark"),
        // Salida del autodiagnóstico (formato de máquina).
        ("App.xaml.cs", "ERROR\\n\0\\n"),
    ];

    [GeneratedRegex(@"[\p{L}]+")]
    private static partial Regex Words();

    [GeneratedRegex(@"^[\p{L}\p{N}_.\-:/\\=]*$")]
    private static partial Regex IdentifierLike();

    [GeneratedRegex(@"^[a-z0-9_]+=")]
    private static partial Regex SelfTestKey();

    public static TheoryData<string> CSharpFiles() =>
        new(new[] { SourceTree.AppSource, SourceTree.InteropSource }
            .SelectMany(p => SourceTree.SourceFiles(p, "*.cs").Select(f => Path.GetRelativePath(Path.Combine(SourceTree.RepoRoot, "app", "src"), f))));

    [Theory]
    [MemberData(nameof(CSharpFiles))]
    public void CSharpHasNoHardCodedVisibleText(string file)
    {
        var path = Path.Combine(SourceTree.RepoRoot, "app", "src", file);
        var name = Path.GetFileName(path);
        var values = SourceTree.ResourcePairs.SelectMany(p => SourceTree.ReadResx(p.Neutral).Concat(SourceTree.ReadResx(p.English)))
            .Select(k => k.Value.Trim()).ToHashSet(StringComparer.Ordinal);
        var bad = new List<string>();
        foreach (var (line, text) in SourceTree.CSharpLiterals(File.ReadAllText(path)))
        {
            var words = Words().Matches(text.Replace('\0', ' ')).Select(m => m.Value).ToList();
            if (words.All(w => w.Length < 2) || CSharpAllowed.Contains((name, text)))
            {
                continue;
            }
            // Identificadores (claves de recursos, AutomationId, nombres de fichero, URI...) salvo que coincidan
            // con un texto traducible: así una palabra suelta de la interfaz («Listo») no pasa por identificador.
            var compact = text.Replace("\0", "", StringComparison.Ordinal);
            if (IdentifierLike().IsMatch(compact) && !values.Contains(compact.Trim()))
            {
                continue;
            }
            // Siglas técnicas (LBA, GPT, APM...) sin texto en ningún idioma, y claves del autodiagnóstico.
            if (words.All(w => w.Length <= 5 && w.All(char.IsAsciiLetterUpper)) || SelfTestKey().IsMatch(text)
                || text.StartsWith("pack://application:", StringComparison.Ordinal))
            {
                continue;
            }
            bad.Add($"{line}: \"{text.Replace("\0", "{…}", StringComparison.Ordinal)}\"");
        }
        Assert.True(bad.Count == 0, $"{file}: textos fuera de los recursos (use Loc.T/Loc.F o InteropText):\n" + string.Join("\n", bad));
    }

    [Fact]
    public void TheCheckerCatchesHardCodedText()
    {
        // Comprobación del propio detector: estos literales deben verse como texto visible.
        const string sample = "var a = \"Listo\"; var b = $\"Abriendo {x}…\"; // \"comentario\"\nvar c = Loc.T(\"Main_Status_Ready\");";
        var literals = SourceTree.CSharpLiterals(sample).Select(l => l.Text).ToList();
        Assert.Equal(["Listo", "Abriendo \0…", "Main_Status_Ready"], literals);
        Assert.DoesNotMatch(XamlAllowed(), "Abrir imagen");
        Assert.Matches(XamlAllowed(), "Ctrl+Shift+G");
    }
}
