namespace MemRescue.Core.Interop;

/// <summary>Colores (0xRRGGBB) y marca de texto con que el visor presenta un estado de sector.</summary>
/// <param name="Background">Fondo del bloque del sector.</param>
/// <param name="Foreground">Texto sobre ese fondo (contraste ≥ 7:1, WCAG AAA).</param>
/// <param name="Tag">Marca textual breve: el estado nunca se comunica solo con color.</param>
public readonly record struct SectorStateStyle(uint Background, uint Foreground, string Tag);

/// <summary>
/// Paleta del visor por estado de sector. Los no fiables (ilegible, saltado) usan tonos cálidos
/// distintos entre sí y de los fiables; el texto siempre conserva marcas («!! SECTOR NO FIABLE»,
/// la etiqueta del estado) para no depender del color. Hay una variante para el tema claro y otra
/// para el oscuro, ambas con contraste ≥ 7:1 (prueba). Con temas de alto contraste el visor ignora
/// esta paleta y usa los colores del sistema. Las etiquetas están en los recursos de
/// <see cref="InteropText"/>.
/// </summary>
public static class SectorStatePalette
{
    /// <summary>Estilo de un estado en el tema claro (<paramref name="dark"/> falso) u oscuro.</summary>
    public static SectorStateStyle For(SectorState s, bool dark = false) => s switch
    {
        SectorState.Read => new(dark ? 0x1E1E1Eu : 0xFFFFFF, dark ? 0xE6E6E6u : 0x1B1B1B, InteropText.Get("Palette_Read")),
        SectorState.Recovered => new(dark ? 0x0D2C54u : 0xE3F2FD, dark ? 0xD6E8FFu : 0x0D2C54, InteropText.Get("Palette_Recovered")),
        SectorState.Unreadable => new(dark ? 0x4A0B0Bu : 0xFDE0E0, dark ? 0xFFD6D6u : 0x7A0000, InteropText.Get("Palette_Unreadable")),
        SectorState.Skipped => new(dark ? 0x3D2B00u : 0xFFF0C2, dark ? 0xFFE7A3u : 0x5C3B00, InteropText.Get("Palette_Skipped")),
        SectorState.Sparse => new(dark ? 0x263238u : 0xECEFF1, dark ? 0xE1E8EBu : 0x263238, InteropText.Get("Palette_Sparse")),
        _ => new(dark ? 0x000000u : 0xFFFFFF, dark ? 0xFFFFFFu : 0x000000, InteropText.Get("Palette_Unknown")),
    };

    public static IReadOnlyList<SectorState> AllStates { get; } =
        [SectorState.Read, SectorState.Recovered, SectorState.Unreadable, SectorState.Skipped, SectorState.Sparse];

    /// <summary>Razón de contraste WCAG 2.x entre dos colores 0xRRGGBB (1 a 21).</summary>
    public static double ContrastRatio(uint a, uint b)
    {
        var (la, lb) = (Luminance(a), Luminance(b));
        return (Math.Max(la, lb) + 0.05) / (Math.Min(la, lb) + 0.05);
    }

    private static double Luminance(uint rgb)
    {
        static double Channel(uint c)
        {
            var v = c / 255.0;
            return v <= 0.03928 ? v / 12.92 : Math.Pow((v + 0.055) / 1.055, 2.4);
        }
        return 0.2126 * Channel((rgb >> 16) & 0xFF) + 0.7152 * Channel((rgb >> 8) & 0xFF) + 0.0722 * Channel(rgb & 0xFF);
    }
}
