using System.IO;
using System.Windows;
using MemRescue.Core.Interop;
using Microsoft.Win32;

namespace MemRescue;

/// <summary>
/// Elección explícita de la cadena de padres de un disco diferencial VHD/VHDX (ADR-018, addendum). Muestra lo que el
/// diferencial dice de su padre (solo como orientación: nunca se abre esa ruta) y deja elegir los ficheros, del padre
/// inmediato al disco base, con un diálogo de ficheros o escribiendo la ruta. Abrir exige una confirmación explícita.
/// </summary>
public partial class ParentChainDialog : Window
{
    private readonly List<string> _parents = [];

    /// <summary>Indica si el último padre añadido también es diferencial (la cadena no está completa).</summary>
    private bool _lastIsDifferencing = true;

    public ParentChainDialog(string childPath, IReadOnlyList<ExternalHint> hints)
    {
        InitializeComponent();
        IntroText.Text = Loc.F("Dlg_Parent_Intro", Path.GetFileName(childPath));
        HintsBox.Text = FormatHints(hints);
        UpdateState();
    }

    /// <summary>Padres elegidos, del inmediato al base (solo tras <c>DialogResult = true</c>).</summary>
    public IReadOnlyList<string> Parents => _parents;

    /// <summary>El usuario pidió abrir aunque el identificador del padre no coincida.</summary>
    public bool IgnoreLinkMismatch => IgnoreMismatchCheck.IsChecked == true;

    internal static string FormatHints(IReadOnlyList<ExternalHint> hints) =>
        string.Join(Environment.NewLine, hints.Select(h => $"{h.Key}: {h.Value}"));

    private void Browse_Click(object sender, RoutedEventArgs e)
    {
        var dlg = new OpenFileDialog
        {
            Title = Loc.T("Dlg_Parent_PickTitle"),
            Filter = Loc.T("Dlg_Parent_Filter"),
            CheckFileExists = true,
        };
        if (dlg.ShowDialog(this) == true)
        {
            ParentPathBox.Text = dlg.FileName;
            AddPath(dlg.FileName);
        }
    }

    private void Add_Click(object sender, RoutedEventArgs e) => AddPath(ParentPathBox.Text.Trim());

    /// <summary>
    /// Añade un padre a la cadena. Solo se leen sus propias indicaciones (para saber si también es diferencial);
    /// la apertura y la validación del vínculo las hace el motor al pulsar «Abrir».
    /// </summary>
    private void AddPath(string path)
    {
        if (path.Length == 0)
        {
            StatusText.Text = Loc.T("Dlg_Parent_NoPath");
            return;
        }
        string full;
        try
        {
            full = Path.GetFullPath(path);
        }
        catch (Exception ex) when (ex is ArgumentException or NotSupportedException or PathTooLongException)
        {
            StatusText.Text = Loc.F("Fs_PathInvalid", ex.Message);
            return;
        }
        if (_parents.Contains(full, StringComparer.OrdinalIgnoreCase))
        {
            StatusText.Text = Loc.T("Dlg_Parent_Duplicate");
            return;
        }
        if (!_lastIsDifferencing && _parents.Count > 0)
        {
            StatusText.Text = Loc.T("Dlg_Parent_AlreadyComplete");
            return;
        }
        IReadOnlyList<ExternalHint> hints;
        try
        {
            hints = Engine.ExternalHints(full);
        }
        catch (EngineException ex)
        {
            StatusText.Text = Loc.F("Dlg_Parent_Unusable", ex.Message);
            return;
        }
        _parents.Add(full);
        _lastIsDifferencing = hints.Count > 0;
        var label = $"{_parents.Count}. {full}";
        if (_lastIsDifferencing)
        {
            label += Loc.F("Dlg_Parent_AlsoDifferencing",
                hints.FirstOrDefault(h => h.Key is "parent_name" or "relative_path")?.Value ?? Loc.T("Dlg_Parent_SeeHints"));
        }
        ChainList.Items.Add(label);
        ParentPathBox.Clear();
        UpdateState();
    }

    private void Remove_Click(object sender, RoutedEventArgs e)
    {
        if (_parents.Count == 0)
        {
            return;
        }
        _parents.RemoveAt(_parents.Count - 1);
        ChainList.Items.RemoveAt(ChainList.Items.Count - 1);
        _lastIsDifferencing = true;
        if (_parents.Count > 0)
        {
            try
            {
                _lastIsDifferencing = Engine.ExternalHints(_parents[^1]).Count > 0;
            }
            catch (EngineException)
            {
                // Se volverá a comprobar al abrir.
            }
        }
        UpdateState();
    }

    private void Confirm_Changed(object sender, RoutedEventArgs e) => UpdateState();

    private void UpdateState()
    {
        var complete = _parents.Count > 0 && !_lastIsDifferencing;
        if (_parents.Count == 0)
        {
            StatusText.Text = Loc.T("Dlg_Parent_AddImmediate");
        }
        else if (!complete)
        {
            StatusText.Text = Loc.T("Dlg_Parent_Incomplete");
        }
        else
        {
            StatusText.Text = Loc.F(_parents.Count == 1 ? "Dlg_Parent_CompleteOne" : "Dlg_Parent_CompleteMany", _parents.Count);
        }
        OpenButton.IsEnabled = complete && ConfirmCheck.IsChecked == true;
    }

    private void Open_Click(object sender, RoutedEventArgs e)
    {
        if (OpenButton.IsEnabled)
        {
            DialogResult = true;
        }
    }
}
