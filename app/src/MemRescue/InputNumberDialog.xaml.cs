using System.Windows;
using MemRescue.Core.Interop;

namespace MemRescue;

/// <summary>Pide un número (decimal, 0x… o …h) dentro de un rango cerrado [min, max].</summary>
public partial class InputNumberDialog : Window
{
    private readonly ulong _min;
    private readonly ulong _max;

    public InputNumberDialog(string title, string prompt, ulong min, ulong max, ulong initial)
    {
        InitializeComponent();
        Title = title;
        PromptText.Text = prompt;
        _min = min;
        _max = max;
        HintText.Text = Loc.F("Dlg_Input_Hint", min, max);
        ValueBox.Text = initial.ToString(System.Globalization.CultureInfo.InvariantCulture);
        ValueBox.SelectAll();
    }

    public ulong Value { get; private set; }

    private void Ok_Click(object sender, RoutedEventArgs e)
    {
        if (!HexDump.TryParseNumber(ValueBox.Text, out var v))
        {
            ErrorText.Text = Loc.T("Dlg_Input_Invalid");
            return;
        }
        if (v < _min || v > _max)
        {
            ErrorText.Text = Loc.T("Dlg_Input_OutOfRange");
            return;
        }
        Value = v;
        DialogResult = true;
    }
}
