using System.Globalization;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using MemRescue.Core.Interop;

namespace MemRescue;

/// <summary>
/// Pregunta de conflicto de la recuperación (política «Preguntar»): el nombre ya existe en el destino.
/// Cerrar el cuadro sin elegir equivale a renombrar (nunca se sustituye sin una elección explícita).
/// </summary>
public sealed class RecoverConflictDialog : Window
{
    public RecoverDecision Decision { get; private set; } = RecoverDecision.Rename;

    public bool ApplyToAll => _all.IsChecked == true;

    private readonly CheckBox _all;

    public RecoverConflictDialog(RecoverQuestion q)
    {
        Title = Loc.T("Dlg_Conflict_Title");
        SetResourceReference(BackgroundProperty, "WindowBackgroundBrush");
        SetResourceReference(ForegroundProperty, "WindowTextBrush");
        SizeToContent = SizeToContent.WidthAndHeight;
        ResizeMode = ResizeMode.NoResize;
        WindowStartupLocation = WindowStartupLocation.CenterOwner;
        AutomationProperties.SetAutomationId(this, "RecoverConflictDialog");
        var size = q.ExistingSize is { } s ? Loc.F("Dlg_Conflict_Size", s) : "";
        var text = new TextBlock
        {
            Text = Loc.F(q.Directory ? "Dlg_Conflict_ExistsDir" : "Dlg_Conflict_ExistsFile", q.Requested, size, q.Existing) +
                   (q.Directory
                       ? Loc.T("Dlg_Conflict_DirChoices")
                       : Loc.F("Dlg_Conflict_NewSize", q.NewSize) + (q.Deleted ? Loc.T("Dlg_Conflict_DeletedVersion") : "") + "."),
            TextWrapping = TextWrapping.Wrap,
            MaxWidth = 520,
            Margin = new Thickness(0, 0, 0, 10),
        };
        AutomationProperties.SetAutomationId(text, "ConflictText");
        _all = new CheckBox { Content = Loc.T("Dlg_Conflict_ApplyAll"), Margin = new Thickness(0, 0, 0, 10) };
        AutomationProperties.SetAutomationId(_all, "ConflictApplyAllBox");
        var buttons = new WrapPanel();
        void Add(string label, string id, RecoverDecision d)
        {
            var b = new Button { Content = label, Margin = new Thickness(0, 0, 6, 0), Padding = new Thickness(8, 2, 8, 2) };
            AutomationProperties.SetAutomationId(b, id);
            b.Click += (_, _) =>
            {
                Decision = d;
                DialogResult = true;
            };
            buttons.Children.Add(b);
        }
        Add(Loc.T("Dlg_Conflict_Rename"), "ConflictRenameButton", RecoverDecision.Rename);
        Add(Loc.T("Dlg_Conflict_Skip"), "ConflictSkipButton", RecoverDecision.Skip);
        Add(q.Directory ? Loc.T("Dlg_Conflict_Reuse") : Loc.T("Dlg_Conflict_SkipIdentical"), "ConflictSkipIdenticalButton", RecoverDecision.SkipIfIdentical);
        if (!q.Directory)
        {
            Add(Loc.T("Dlg_Conflict_Overwrite"), "ConflictOverwriteButton", RecoverDecision.Overwrite);
        }
        Add(Loc.T("Dlg_Conflict_Cancel"), "ConflictCancelButton", RecoverDecision.Cancel);
        Content = new StackPanel { Margin = new Thickness(12), Children = { text, _all, buttons } };
    }
}
