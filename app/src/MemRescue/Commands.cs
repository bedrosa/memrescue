using System.Windows.Input;

namespace MemRescue;

/// <summary>Comandos de la ventana principal con sus atajos de teclado.</summary>
public static class Commands
{
    public static readonly RoutedUICommand GoToSector = new(Loc.T("Cmd_GoToSector"), nameof(GoToSector), typeof(Commands),
        [new KeyGesture(Key.G, ModifierKeys.Control)]);

    public static readonly RoutedUICommand GoToOffset = new(Loc.T("Cmd_GoToOffset"), nameof(GoToOffset), typeof(Commands),
        [new KeyGesture(Key.G, ModifierKeys.Control | ModifierKeys.Shift)]);

    // RePág/AvPág se gestionan en la ventana (sin modificadores no se admiten como KeyGesture en todos los casos).
    public static readonly RoutedUICommand PrevSector = new(Loc.T("Cmd_PrevSector"), nameof(PrevSector), typeof(Commands));

    public static readonly RoutedUICommand NextSector = new(Loc.T("Cmd_NextSector"), nameof(NextSector), typeof(Commands));

    public static readonly RoutedUICommand FirstSector = new(Loc.T("Cmd_FirstSector"), nameof(FirstSector), typeof(Commands),
        [new KeyGesture(Key.Home, ModifierKeys.Control)]);

    public static readonly RoutedUICommand LastSector = new(Loc.T("Cmd_LastSector"), nameof(LastSector), typeof(Commands),
        [new KeyGesture(Key.End, ModifierKeys.Control)]);

    public static readonly RoutedUICommand OpenRange = new(Loc.T("Cmd_OpenRange"), nameof(OpenRange), typeof(Commands),
        [new KeyGesture(Key.R, ModifierKeys.Control | ModifierKeys.Shift)]);

    public static readonly RoutedUICommand OpenFileSystem = new(Loc.T("Cmd_OpenFileSystem"), nameof(OpenFileSystem), typeof(Commands),
        [new KeyGesture(Key.F, ModifierKeys.Control | ModifierKeys.Shift)]);

    public static readonly RoutedUICommand CopyHex = new(Loc.T("Cmd_CopyHex"), nameof(CopyHex), typeof(Commands),
        [new KeyGesture(Key.C, ModifierKeys.Control | ModifierKeys.Shift)]);

    /// <summary>Vuelve a leer los textos de los comandos en el idioma actual.</summary>
    internal static void Relabel()
    {
        GoToSector.Text = Loc.T("Cmd_GoToSector");
        GoToOffset.Text = Loc.T("Cmd_GoToOffset");
        PrevSector.Text = Loc.T("Cmd_PrevSector");
        NextSector.Text = Loc.T("Cmd_NextSector");
        FirstSector.Text = Loc.T("Cmd_FirstSector");
        LastSector.Text = Loc.T("Cmd_LastSector");
        OpenRange.Text = Loc.T("Cmd_OpenRange");
        OpenFileSystem.Text = Loc.T("Cmd_OpenFileSystem");
        CopyHex.Text = Loc.T("Cmd_CopyHex");
    }
}
