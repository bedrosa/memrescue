using System.Collections.ObjectModel;
using System.Globalization;
using System.IO;
using System.Text;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Automation;
using System.Windows.Documents;
using System.Windows.Input;
using System.Windows.Media;
using MemRescue.Core.Interop;
using Microsoft.Win32;

namespace MemRescue;

/// <summary>Origen abierto en la sesión (imagen, contenedor, imagen dividida o rango), en solo lectura.</summary>
public sealed class SourceEntry(Source source, ImageFormat detected, bool forcedRaw, string? label = null, bool tolerant = false) : IDisposable
{
    public Source Source { get; } = source;

    /// <summary>Contenedor abierto en modo tolerante (bloques con entradas de asignación dañadas descartados).</summary>
    public bool Tolerant { get; } = tolerant;

    public ImageInfo Info => Source.Info;

    public ImageFormat Detected { get; } = detected;

    public bool ForcedRaw { get; } = forcedRaw;

    /// <summary>Primer sector mostrado en el visor.</summary>
    public ulong CurrentLba { get; set; }

    public string FileName => label ?? Path.GetFileName(Info.Path);

    public string Summary => $"{MainWindow.FormatSize(Info.SizeBytes)} · {Info.SectorCount:N0} × {Info.SectorSize} B"
        + (Tolerant ? Loc.T("Source_TolerantSuffix") : "");

    /// <summary>Tabla de particiones leída (se lee al seleccionar el origen por primera vez).</summary>
    public PartitionTable? Partitions { get; set; }

    /// <summary>Última búsqueda de particiones perdidas (solo a petición) y su resultado.</summary>
    public PartitionSearchTask? Search { get; set; }

    public PartitionSearchResult? SearchResult { get; set; }

    /// <summary>Sistema de archivos NTFS abierto (a petición) y los directorios ya listados.</summary>
    public NtfsVolume? Ntfs { get; set; }

    public Dictionary<ulong, NtfsDirectoryListing> FsListings { get; } = [];

    /// <summary>«Mostrar borrados» en este origen y la búsqueda de borrados (a petición, una vez).</summary>
    public bool FsShowDeleted { get; set; }

    public NtfsDeletedScan? FsDeleted { get; set; }

    /// <summary>Árbol virtual del volumen (pestaña Recuperación, #26), construido a petición.</summary>
    public VirtualFileSystem? Vfs { get; set; }

    public void Dispose()
    {
        Vfs?.Dispose();
        Ntfs?.Dispose();
        Search?.Dispose();
        Partitions?.Dispose();
        Source.Dispose();
    }
}

/// <summary>Fila de la lista de particiones (textos ya formateados para la vista y UI Automation).</summary>
public sealed class PartitionRow(PartitionEntry entry, uint sectorSize)
{
    public PartitionEntry Entry { get; } = entry;

    public int Number => Entry.Number;

    public string Origin => Entry.OriginLabel;

    public string ActiveText => Entry.Active ? Loc.T("Common_Yes") : "";

    public string StartText => Entry.StartLba.ToString("N0", CultureInfo.CurrentCulture);

    public string EndText => Entry.EndLba.ToString("N0", CultureInfo.CurrentCulture);

    public string SizeText => MainWindow.FormatSize(Entry.SectorCount * sectorSize);

    public string Type => Entry.TypeLabel;

    /// <summary>Nombre GPT (vacío en MBR).</summary>
    public string Name => Entry.Name;

    public string ConfidenceText => Entry.Confidence.Label();

    public string AutomationId => "Partition" + Entry.Number.ToString(CultureInfo.InvariantCulture);

    public string AutomationName =>
        Loc.F("Partition_Row_Name", Entry.Number, Entry.OriginLabel, Entry.StartLba, Entry.EndLba, Entry.SectorCount, Entry.TypeLabel,
            Entry.Name.Length > 0 ? Loc.F("Partition_Row_GptName", Entry.Name) : "", Entry.Active ? Loc.T("Partition_Row_Active") : "",
            Entry.Confidence.Label());

    public string Details => Entry.Anomalies.Count == 0
        ? AutomationName
        : AutomationName + "\n" + string.Join("\n", Entry.Anomalies.Select(a => a.ToString()));
}

/// <summary>Fila de la lista de volúmenes encontrados (textos ya formateados para la vista y UI Automation).</summary>
public sealed class FoundVolumeRow(FoundVolume volume, uint sectorSize)
{
    public FoundVolume Volume { get; } = volume;

    public int Number => Volume.Number;

    public string State => Volume.StateLabel;

    public string FileSystem => Volume.FileSystem.Label();

    public string StartText => Volume.StartLba.ToString("N0", CultureInfo.CurrentCulture);

    public string EndText => Volume.EndLba.ToString("N0", CultureInfo.CurrentCulture);

    public string SizeText => MainWindow.FormatSize(Volume.SectorCount * sectorSize);

    public string Indicators => Volume.Indicators;

    public string ConfidenceText => Volume.Confidence.Label();

    public string Origin => $"{Volume.TierLabel}: {Volume.Origin}";

    public string AutomationId => "FoundVolume" + Volume.Number.ToString(CultureInfo.InvariantCulture);

    public string AutomationName =>
        Loc.F("FoundVolume_Row_Name", Volume.Number, Volume.StateLabel, Volume.FileSystem.Label(), Volume.StartLba, Volume.EndLba,
            Volume.SectorCount, Volume.Indicators, Volume.Primary.Label(), Volume.Backup.Label(), Volume.Confidence.Label());

    public string Details => Volume.Anomalies.Count == 0
        ? AutomationName
        : AutomationName + "\n" + string.Join("\n", Volume.Anomalies.Select(a => a.ToString()));
}

public partial class MainWindow : Window
{
    private readonly ObservableCollection<SourceEntry> _sources = [];
    private CancellationTokenSource? _hashCts;
    private CancellationTokenSource? _verifyCts;
    private int _pageRequest;
    private bool _syncingScroll;

    /// <summary>Preferencias del usuario (patrones de relleno). Nunca se guardan junto a las imágenes.</summary>
    private readonly SettingsStore _settingsStore = SettingsStore.ForCurrentUser();
    private UserSettings _settings;

    /// <summary>Texto plano del volcado mostrado (copiar al portapapeles, autodiagnóstico).</summary>
    private string _hexText = "";

    public MainWindow()
    {
        InitializeComponent();
        SourcesList.ItemsSource = _sources;
        _settings = App.Settings ?? _settingsStore.Load(out _);
        EngineStatusText.Text = Loc.F("Status_Engine", Engine.EngineVersion, Engine.AbiVersion);
        Log(Loc.F("Log_EngineLoaded", Engine.EngineVersion, Engine.AbiVersion));
        if (App.SettingsWarning is { } settingsWarning)
        {
            Log(Loc.F("Log_SettingsWarning", settingsWarning, _settingsStore.Path));
        }
        Log(Loc.F("Log_FillPatterns", _settings.BadFill.Describe(), _settings.SkipFill.Describe()));
        BuildLegend();
        InputBindings.Add(new KeyBinding(ApplicationCommands.Close, Key.F4, ModifierKeys.Control));
        PreviewKeyDown += Window_PreviewKeyDown;
        ContentRendered += OnContentRendered;
        SystemParameters.StaticPropertyChanged += SystemParameters_Changed;
        Loc.LanguageChanged += OnLanguageChanged;
        ThemeManager.ThemeChanged += OnThemeChanged;
        SyncPreferenceMenus();
        Closed += (_, _) =>
        {
            SystemParameters.StaticPropertyChanged -= SystemParameters_Changed;
            Loc.LanguageChanged -= OnLanguageChanged;
            ThemeManager.ThemeChanged -= OnThemeChanged;
            foreach (var s in _sources)
            {
                s.Dispose();
            }
        };
    }

    private SourceEntry? Selected => SourcesList.SelectedItem as SourceEntry;

    /// <summary>Tamaño de sector elegido para abrir; 0 = automático (nativo del formato, 512 en RAW).</summary>
    private uint SelectedSectorSize =>
        uint.TryParse(((ComboBoxItem)SectorSizeBox.SelectedItem).Content.ToString(), NumberStyles.None, CultureInfo.InvariantCulture, out var v)
            ? v
            : 0;

    private uint PageSectors =>
        uint.Parse(((ComboBoxItem)PageSizeBox.SelectedItem).Content.ToString()!, CultureInfo.InvariantCulture);

    internal static string FormatSize(ulong bytes)
    {
        string[] units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
        double v = bytes;
        var i = 0;
        while (v >= 1024 && i < units.Length - 1)
        {
            v /= 1024;
            i++;
        }
        return i == 0 ? $"{bytes} B" : $"{v:0.##} {units[i]}";
    }

    private void Log(string message)
    {
        LogList.Items.Add($"{DateTime.Now:HH:mm:ss}  {message}");
        LogList.ScrollIntoView(LogList.Items[^1]);
    }

    private void ShowError(string title, EngineException ex)
    {
        Log(Loc.F("Log_EngineError", title, ex.Status, ex.Message));
        var hint = ex.Status switch
        {
            EngineStatus.Corrupt => "\n\n" + Loc.T("Error_Hint_Corrupt"),
            EngineStatus.ExternalReference => "\n\n" + Loc.T("Error_Hint_ExternalReference"),
            EngineStatus.ExternalMismatch => "\n\n" + Loc.T("Error_Hint_ExternalMismatch"),
            EngineStatus.UnsupportedFeature => "\n\n" + Loc.T("Error_Hint_Unsupported"),
            _ => "",
        };
        MessageBox.Show(this, ex.Message + hint, title, MessageBoxButton.OK, MessageBoxImage.Warning);
    }

    // ---------- Abrir / cerrar ----------

    private async void OpenImage_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        var dlg = new OpenFileDialog
        {
            Title = Loc.T("Open_DialogTitle"),
            Filter = Loc.T("Open_DialogFilter"),
            CheckFileExists = true,
        };
        if (dlg.ShowDialog(this) == true)
        {
            await OpenImageAsync(dlg.FileName, SelectedSectorSize, interactive: true);
        }
    }

    /// <summary>
    /// Abre un origen. Los contenedores soportados (VHD, VHDX, VMDK monolithicSparse) se interpretan;
    /// si el fichero es el primer segmento de una imagen dividida se ofrece abrir el conjunto; si
    /// parece un contenedor sin lector, se pregunta antes de tratarlo como RAW.
    /// </summary>
    internal async Task<SourceEntry?> OpenImageAsync(string path, uint sectorSize, bool interactive)
    {
        try
        {
            StatusText.Text = Loc.T("Status_OpeningImage");
            var format = await Task.Run(() => Engine.Probe(path));
            var forceRaw = false;
            var split = false;
            if (format == ImageFormat.VmdkDescriptor)
            {
                return await OpenVmdkDescriptorAsync(path, sectorSize, interactive);
            }
            if (format == ImageFormat.Raw && interactive && LooksLikeFirstSegment(path))
            {
                IReadOnlyList<string> segments = [];
                try
                {
                    segments = await Task.Run(() => Engine.DiscoverSplit(path));
                }
                catch (EngineException ex)
                {
                    Log(Loc.F("Log_SplitEnumFailed", ex.Status, ex.Message));
                }
                if (segments.Count > 1)
                {
                    var list = string.Join("\n", segments.Take(12).Select(Path.GetFileName));
                    if (segments.Count > 12)
                    {
                        list += "\n" + Loc.F("Split_More", segments.Count - 12);
                    }
                    var answer = MessageBox.Show(this,
                        Loc.F("Split_Question", Path.GetFileName(path), segments.Count, list),
                        Loc.T("Split_Title"), MessageBoxButton.YesNoCancel, MessageBoxImage.Question, MessageBoxResult.Yes);
                    if (answer == MessageBoxResult.Cancel)
                    {
                        return null;
                    }
                    split = answer == MessageBoxResult.Yes;
                }
            }
            else if (!IsReadable(format))
            {
                Log(Loc.F("Log_FormatNoReader", Path.GetFileName(path), format));
                if (!interactive)
                {
                    return null;
                }
                var answer = MessageBox.Show(this,
                    Loc.F("Unsupported_Question", format),
                    Loc.T("Unsupported_Title"), MessageBoxButton.YesNo, MessageBoxImage.Question, MessageBoxResult.No);
                if (answer != MessageBoxResult.Yes)
                {
                    return null;
                }
                forceRaw = true;
            }
            // Disco diferencial: el usuario elige y confirma la cadena de padres (nunca se abre el padre por su cuenta).
            IReadOnlyList<string>? parents = null;
            var ignoreMismatch = false;
            if (!forceRaw && format is ImageFormat.Vhd or ImageFormat.Vhdx)
            {
                IReadOnlyList<ExternalHint> hints = [];
                try
                {
                    hints = await Task.Run(() => Engine.ExternalHints(path));
                }
                catch (EngineException ex)
                {
                    Log(Loc.F("Log_ParentHintsFailed", path, ex.Status, ex.Message));
                }
                if (hints.Count > 0)
                {
                    Log(Loc.F("Log_Differencing", Path.GetFileName(path), string.Join("; ", hints.Select(h => $"{h.Key}={h.Value}"))));
                    if (interactive)
                    {
                        var dlg = new ParentChainDialog(path, hints) { Owner = this };
                        if (dlg.ShowDialog() != true)
                        {
                            Log(Loc.F("Log_NoParentChain", path));
                            return null;
                        }
                        parents = dlg.Parents;
                        ignoreMismatch = dlg.IgnoreLinkMismatch;
                    }
                }
            }
            Source source;
            var tolerant = false;
            try
            {
                source = await Task.Run(() => parents is null
                    ? Engine.OpenSource(path, sectorSize, forceRaw, split)
                    : Engine.OpenSourceWithParents(path, parents, sectorSize, ignoreLinkMismatch: ignoreMismatch));
            }
            catch (EngineException ex) when (ex.Status == EngineStatus.Corrupt && !forceRaw && !split
                && format is ImageFormat.Vhd or ImageFormat.Vhdx or ImageFormat.Vmdk)
            {
                if (await OfferTolerantAsync(path, sectorSize, ex, interactive, parents, ignoreMismatch) is not { } t)
                {
                    return null;
                }
                source = t;
                tolerant = true;
            }
            var entry = new SourceEntry(source, format, forceRaw, tolerant: tolerant);
            AddSource(entry);
            Log(Loc.F("Log_SourceOpened", path, source.Description, entry.Info.SizeBytes, entry.Info.SectorCount, entry.Info.SectorSize));
            for (var i = 0; i < (parents?.Count ?? 0); i++)
            {
                Log(Loc.F("Log_ParentChosen", i + 1, parents![i]));
            }
            // La descripción la redacta el motor (en español): marca así un padre no verificado.
            if (ignoreMismatch && source.Description.Contains(EngineUnverifiedMarker, StringComparison.Ordinal))
            {
                Log(Loc.T("Log_ParentMismatchAccepted"));
            }
            if (entry.Info.TrailingBytes > 0)
            {
                Log(Loc.F("Log_TrailingBytes", entry.Info.TrailingBytes, entry.Info.SectorSize));
            }
            return entry;
        }
        catch (EngineException ex)
        {
            if (interactive)
            {
                ShowError(Loc.T("Error_OpenImage"), ex);
            }
            else
            {
                Log(Loc.F("Log_OpenFailed", path, ex.Status, ex.Message));
            }
            return null;
        }
        finally
        {
            StatusText.Text = Loc.T("Main_Status_Ready");
        }
    }

    /// <summary>
    /// Descriptor VMDK separado (incidencia 11, ADR-018): se listan sus extensiones sin abrir ninguna y
    /// el usuario elige o confirma uno a uno el fichero de cada una en <see cref="VmdkExtentsDialog"/>.
    /// Solo entonces se abre el disco con esos ficheros (el motor no abre ningún otro). Sin interacción
    /// (restauración de sesión) no se abre: las aprobaciones no se guardan.
    /// </summary>
    private async Task<SourceEntry?> OpenVmdkDescriptorAsync(string path, uint sectorSize, bool interactive)
    {
        var list = await Task.Run(() => Engine.ListVmdkExtents(path));
        Log(Loc.F("Log_VmdkDescriptor", Path.GetFileName(path), list.Summary));
        if (!interactive)
        {
            Log(Loc.F("Log_VmdkNeedsConfirmation", path));
            return null;
        }
        var dlg = new VmdkExtentsDialog(path, list) { Owner = this };
        if (dlg.ShowDialog() != true)
        {
            Log(Loc.F("Log_VmdkNotConfirmed", path));
            return null;
        }
        var approved = dlg.Approved;
        foreach (var a in approved)
        {
            Log(Loc.F("Log_VmdkExtentApproved", a.Name, a.Path));
        }
        var source = await Task.Run(() => Engine.OpenVmdk(path, approved, sectorSize));
        var entry = new SourceEntry(source, ImageFormat.VmdkDescriptor, false);
        AddSource(entry);
        Log(Loc.F("Log_SourceOpened", path, source.Description, entry.Info.SizeBytes, entry.Info.SectorCount, entry.Info.SectorSize));
        return entry;
    }

    /// <summary>
    /// La apertura estricta de un contenedor falló con <see cref="EngineStatus.Corrupt"/>. Se evalúa
    /// en solo lectura si el daño se limita a las estructuras de asignación (el modo tolerante solo
    /// abre la imagen en ese caso; con cabeceras o metadatos críticos dañados vuelve a fallar) y, si
    /// es así, se pide confirmación explícita antes de abrirla en modo tolerante. Si el usuario no
    /// confirma, el origen evaluado se cierra sin añadirse a la sesión.
    /// </summary>
    private async Task<Source?> OfferTolerantAsync(string path, uint sectorSize, EngineException strictError, bool interactive,
        IReadOnlyList<string>? parents = null, bool ignoreMismatch = false)
    {
        Source candidate;
        try
        {
            candidate = await Task.Run(() => parents is null
                ? Engine.OpenSource(path, sectorSize, tolerant: true)
                : Engine.OpenSourceWithParents(path, parents, sectorSize, tolerant: true, ignoreLinkMismatch: ignoreMismatch));
        }
        catch (EngineException)
        {
            throw strictError; // Daño en estructuras críticas: se informa el error original.
        }
        Log(Loc.F("Log_StrictRejected", strictError.Message, candidate.Description));
        var answer = interactive
            ? MessageBox.Show(this,
                Loc.F("Tolerant_Question", Path.GetFileName(path), strictError.Message, candidate.Description),
                Loc.T("Tolerant_Title"), MessageBoxButton.YesNo, MessageBoxImage.Warning, MessageBoxResult.No)
            : MessageBoxResult.No;
        if (answer != MessageBoxResult.Yes)
        {
            candidate.Dispose();
            Log(Loc.F("Log_TolerantDeclined", path));
            return null;
        }
        Log(Loc.F("Log_TolerantAccepted", path));
        return candidate;
    }

    /// <summary>Formatos con lector en el motor (VMDK descriptor: el motor informa de la referencia externa).</summary>
    private static bool IsReadable(ImageFormat f) =>
        f is ImageFormat.Raw or ImageFormat.Vhd or ImageFormat.Vhdx or ImageFormat.Vmdk or ImageFormat.VmdkDescriptor;

    private static bool LooksLikeFirstSegment(string path)
    {
        var ext = Path.GetExtension(path);
        return ext.Length >= 4 && ext[1..].All(char.IsAsciiDigit) && ext[1..].TrimStart('0') is "" or "1";
    }

    private void AddSource(SourceEntry entry)
    {
        _sources.Add(entry);
        SourcesList.SelectedItem = entry;
        MainTabs.SelectedItem = SectorsTab;
    }

    private void OpenRange_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        if (Selected is not { } s || s.Info.SectorCount == 0)
        {
            return;
        }
        var total = s.Info.SectorCount;
        var first = new InputNumberDialog(Loc.T("Range_Title"), Loc.T("Range_Start"), 0, total - 1, s.CurrentLba) { Owner = this };
        if (first.ShowDialog() != true)
        {
            return;
        }
        var maxCount = total - first.Value;
        var second = new InputNumberDialog(Loc.T("Range_Title"),
            Loc.F("Range_Count", maxCount, first.Value), 1, maxCount, maxCount) { Owner = this };
        if (second.ShowDialog() != true)
        {
            return;
        }
        _ = OpenRangeAsync(s, first.Value, second.Value);
    }

    /// <summary>Abre un rango de sectores del origen como un origen independiente.</summary>
    internal async Task<SourceEntry?> OpenRangeAsync(SourceEntry parent, ulong start, ulong count)
    {
        try
        {
            var src = await Task.Run(() => parent.Source.OpenRange(start, count));
            var entry = new SourceEntry(src, parent.Detected, parent.ForcedRaw,
                $"{parent.FileName} [LBA {start:N0}–{start + count - 1:N0}]", parent.Tolerant);
            AddSource(entry);
            Log(Loc.F("Log_RangeOpened", src.Description, count));
            return entry;
        }
        catch (EngineException ex)
        {
            ShowError(Loc.T("Error_OpenRange"), ex);
            return null;
        }
    }

    private void HasSource_CanExecute(object sender, CanExecuteRoutedEventArgs e) => e.CanExecute = Selected is not null;

    private void CloseSource_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        if (Selected is not { } s)
        {
            return;
        }
        _hashCts?.Cancel();
        _verifyCts?.Cancel();
        _sources.Remove(s);
        s.Dispose();
        Log(Loc.F("Log_SourceClosed", s.FileName));
        SourcesList.SelectedItem = _sources.LastOrDefault();
    }

    private void SourcesList_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        var s = Selected;
        var has = s is not null;
        NoSourceText.Visibility = has ? Visibility.Collapsed : Visibility.Visible;
        PropsGrid.Visibility = has ? Visibility.Visible : Visibility.Collapsed;
        NoSourceSectorsText.Visibility = NoSourceText.Visibility;
        HexView.Visibility = PropsGrid.Visibility;
        CommandManager.InvalidateRequerySuggested();
        LbaScrollBar.Visibility = PropsGrid.Visibility;
        if (s is null)
        {
            ClearPartitionsView(Loc.T("Partitions_NoSource"));
            SetHexMessage("");
            SectorStatesPanel.Children.Clear();
            SectorInfoText.Text = "";
            PositionText.Text = "";
            UntrustedBanner.Visibility = Visibility.Collapsed;
            TolerantBanner.Visibility = Visibility.Collapsed;
            ShowFileSystem(null);
            UpdateRecoverView();
            return;
        }
        ShowFileSystem(s);
        UpdateRecoverView();
        TolerantBanner.Visibility = s.Tolerant ? Visibility.Visible : Visibility.Collapsed;
        TolerantBannerText.Text = s.Tolerant
            ? Loc.F("Banner_Tolerant", s.Source.Description)
            : "";
        PropPath.Text = s.Info.Path;
        PropFormat.Text = s.Source.Description;
        PropDetails.Text = s.Source.RangeStart is { } rs
            ? Loc.F("Props_Details_Range", rs)
            : s.ForcedRaw ? Loc.F("Props_Details_ForcedRaw", s.Detected) : Loc.F("Props_Details_Detected", s.Detected);
        _syncingScroll = true;
        try
        {
            LbaScrollBar.Maximum = s.Info.SectorCount == 0 ? 0 : s.Info.SectorCount - 1;
            LbaScrollBar.Value = s.CurrentLba;
            LbaScrollBar.LargeChange = Math.Max(1, PageSectors);
            LbaScrollBar.ViewportSize = Math.Max(1, PageSectors);
        }
        finally
        {
            _syncingScroll = false;
        }
        PropSize.Text = Loc.F("Props_SizeValue", s.Info.SizeBytes, FormatSize(s.Info.SizeBytes));
        PropSector.Text = Loc.F("Props_SectorSizeValue", s.Info.SectorSize);
        PropSectors.Text = $"{s.Info.SectorCount:N0} (LBA 0 – {(s.Info.SectorCount == 0 ? 0 : s.Info.SectorCount - 1):N0})";
        PropTrailing.Text = $"{s.Info.TrailingBytes}";
        _ = ShowSectorAsync(s.CurrentLba);
        _ = ShowPartitionsAsync(s);
    }

    // ---------- Particiones ----------

    private void ShowPartitionsTab_Click(object sender, RoutedEventArgs e) => MainTabs.SelectedItem = PartitionsTab;

    private void ClearPartitionsView(string message)
    {
        PartitionsList.ItemsSource = null;
        PartitionAnomaliesList.Items.Clear();
        PartitionSchemeText.Text = message;
        OpenPartitionButton.IsEnabled = false;
        OpenPartitionFileSystemButton.IsEnabled = false;
        ShowFoundVolumes(Selected);
    }

    /// <summary>
    /// Muestra la tabla de particiones del origen (la lee la primera vez, en segundo plano). La lectura
    /// es tolerante: un sector de tabla ilegible aparece como anomalía, nunca se interpreta.
    /// </summary>
    internal async Task<PartitionTable?> ShowPartitionsAsync(SourceEntry s, bool reload = false)
    {
        if (reload && s.Partitions is { } old)
        {
            s.Partitions = null;
            old.Dispose();
        }
        if (s.Partitions is null)
        {
            ClearPartitionsView(Loc.T("Partitions_Reading"));
            try
            {
                var table = await Task.Run(() => s.Source.ReadPartitions());
                if (s.Partitions is not null || !_sources.Contains(s))
                {
                    table.Dispose(); // otra lectura terminó antes o el origen se cerró
                }
                else
                {
                    s.Partitions = table;
                    Log(Loc.F("Log_Partitions", s.FileName, table.Scheme.Label(), table.Partitions.Count, table.Confidence.Label(), table.AllAnomalies.Count()));
                }
            }
            catch (EngineException ex)
            {
                Log(Loc.F("Log_PartitionsFailed", s.FileName, ex.Status, ex.Message));
                if (Selected == s)
                {
                    ClearPartitionsView(Loc.F("Partitions_Failed", ex.Message));
                }
                return null;
            }
        }
        if (Selected != s || s.Partitions is not { } t)
        {
            return s.Partitions;
        }
        var gpt = !t.HasGpt ? ""
            : t.GptSelected switch
            {
                GptCopyInUse.Primary => Loc.T("Partitions_Gpt_Primary"),
                GptCopyInUse.Backup => Loc.T("Partitions_Gpt_Backup"),
                _ => Loc.T("Partitions_Gpt_None"),
            };
        var shift = t.Shift != 0 ? Loc.F("Partitions_Shift", t.Shift) : "";
        PartitionSchemeText.Text =
            Loc.F("Partitions_Scheme", t.Scheme.Label(), t.Partitions.Count, t.Confidence.Label()) + gpt + shift;
        PartitionsList.ItemsSource = t.Partitions.Select(p => new PartitionRow(p, t.SectorSize)).ToList();
        PartitionAnomaliesList.Items.Clear();
        foreach (var a in t.Anomalies)
        {
            PartitionAnomaliesList.Items.Add(Loc.F("Partitions_Anomaly_Table", a));
        }
        foreach (var p in t.Partitions)
        {
            foreach (var a in p.Anomalies)
            {
                PartitionAnomaliesList.Items.Add(Loc.F("Partitions_Anomaly_Partition", p.Number, a));
            }
        }
        if (PartitionAnomaliesList.Items.Count == 0)
        {
            PartitionAnomaliesList.Items.Add(Loc.T("Partitions_Anomaly_None"));
        }
        OpenPartitionButton.IsEnabled = false;
        OpenPartitionFileSystemButton.IsEnabled = false;
        ShowFoundVolumes(s);
        return t;
    }

    private void PartitionsList_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        OpenPartitionButton.IsEnabled = PartitionsList.SelectedItem is PartitionRow;
        OpenPartitionFileSystemButton.IsEnabled = PartitionsList.SelectedItem is PartitionRow;
    }

    private void PartitionsList_MouseDoubleClick(object sender, MouseButtonEventArgs e) => OpenPartition_Click(sender, e);

    private void RefreshPartitions_Click(object sender, RoutedEventArgs e)
    {
        if (Selected is { } s)
        {
            _ = ShowPartitionsAsync(s, reload: true);
        }
    }

    private void OpenPartition_Click(object sender, RoutedEventArgs e)
    {
        if (Selected is { } s && PartitionsList.SelectedItem is PartitionRow row)
        {
            _ = OpenPartitionAsync(s, row.Entry);
        }
    }

    /// <summary>Abre una partición del origen como un origen independiente y la muestra en el visor.</summary>
    internal async Task<SourceEntry?> OpenPartitionAsync(SourceEntry parent, PartitionEntry p)
    {
        if (parent.Partitions is not { } table)
        {
            return null;
        }
        // Nunca se aplica en silencio el desplazamiento de una imagen: se pide confirmación.
        var applyShift = false;
        if (p.Origin == PartitionOrigin.Gpt && table.Shift != 0)
        {
            var image = (long)p.StartLba - table.Shift;
            var answer = MessageBox.Show(this,
                Loc.F("Shift_PartitionQuestion", table.Shift, p.Number, p.StartLba, image),
                Loc.T("Shift_Title"), MessageBoxButton.YesNo, MessageBoxImage.Question, MessageBoxResult.No);
            if (answer != MessageBoxResult.Yes)
            {
                Log(Loc.F("Log_PartitionShiftDeclined", p.Number));
                return null;
            }
            applyShift = true;
        }
        try
        {
            var src = await Task.Run(() => table.OpenPartition(p.Index, applyShift));
            var entry = new SourceEntry(src, parent.Detected, parent.ForcedRaw,
                Loc.F("Source_PartitionLabel", parent.FileName, p.Number, p.StartLba, p.EndLba, applyShift ? Loc.F("Source_PartitionShift", table.Shift) : ""),
                parent.Tolerant);
            AddSource(entry);
            Log(Loc.F("Log_PartitionOpened", p.Number, src.Description, src.Info.SectorCount, p.Confidence.Label()));
            return entry;
        }
        catch (EngineException ex)
        {
            ShowError(Loc.T("Error_OpenPartition"), ex);
            return null;
        }
    }

    // ---------- Búsqueda exprés de particiones perdidas (#15) ----------

    private CancellationTokenSource? _searchCts;

    /// <summary>Muestra el resultado de la última búsqueda del origen (o el aviso de que no se ha buscado).</summary>
    private void ShowFoundVolumes(SourceEntry? s)
    {
        var searching = _searchCts is not null;
        FindPartitionsButton.IsEnabled = s is not null && !searching;
        OpenFoundVolumeButton.IsEnabled = false;
        OpenFoundFileSystemButton.IsEnabled = false;
        if (s?.SearchResult is not { } r)
        {
            FoundVolumesList.ItemsSource = null;
            if (!searching)
            {
                SearchProgressBar.Value = 0;
                SearchStatusText.Text = s is null ? Loc.T("Search_NoSource") : Loc.T("Search_NotSearched");
            }
            return;
        }
        var shift = r.ShiftBytes is { } d
            ? Loc.F("Search_Shift", d / r.SectorSize)
            : "";
        var found = r.Volumes.Count(v => !v.Listed);
        SearchStatusText.Text =
            Loc.F("Search_Result", r.Status.Label(), r.Volumes.Count, found, r.Reads, r.MaxReads) +
            (r.UnverifiableSectors > 0 ? Loc.F("Search_Unverifiable", r.UnverifiableSectors) : "") + shift;
        FoundVolumesList.ItemsSource = r.Volumes.Select(v => new FoundVolumeRow(v, r.SectorSize)).ToList();
    }

    private void FindPartitions_Click(object sender, RoutedEventArgs e)
    {
        if (Selected is { } s)
        {
            _ = FindPartitionsAsync(s);
        }
    }

    private void CancelSearch_Click(object sender, RoutedEventArgs e) => _searchCts?.Cancel();

    /// <summary>Lanza la búsqueda exprés sobre el origen, con progreso y cancelación, y muestra el resultado.</summary>
    internal async Task<PartitionSearchResult?> FindPartitionsAsync(SourceEntry s)
    {
        if (_searchCts is not null)
        {
            return null;
        }
        s.Search?.Dispose();
        s.Search = null;
        s.SearchResult = null;
        _searchCts = new CancellationTokenSource();
        FindPartitionsButton.IsEnabled = false;
        CancelSearchButton.IsEnabled = true;
        FoundVolumesList.ItemsSource = null;
        SearchProgressBar.Value = 0;
        SearchStatusText.Text = Loc.T("Search_Running");
        try
        {
            var task = await Task.Run(() => s.Source.StartPartitionSearch());
            s.Search = task;
            var progress = new Progress<TaskProgress>(p =>
            {
                SearchProgressBar.Value = p.Fraction * 100;
                SearchStatusText.Text = Loc.F("Search_Progress", p.Done, p.Total);
            });
            var state = await task.WaitAsync(progress, _searchCts.Token);
            var r = await Task.Run(task.GetResult);
            if (!_sources.Contains(s))
            {
                return null;
            }
            s.SearchResult = r;
            SearchProgressBar.Value = 100;
            Log(Loc.F("Log_Search", s.FileName, r.Status.Label(), state, r.Volumes.Count, r.Reads, r.MaxReads));
            return r;
        }
        catch (EngineException ex)
        {
            Log(Loc.F("Log_SearchFailed", s.FileName, ex.Status, ex.Message));
            SearchStatusText.Text = Loc.F("Search_Failed", ex.Message);
            return null;
        }
        finally
        {
            _searchCts.Dispose();
            _searchCts = null;
            CancelSearchButton.IsEnabled = false;
            if (Selected == s && s.SearchResult is not null)
            {
                ShowFoundVolumes(s);
            }
            else
            {
                FindPartitionsButton.IsEnabled = Selected is not null;
            }
        }
    }

    private void FoundVolumesList_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        OpenFoundVolumeButton.IsEnabled = FoundVolumesList.SelectedItem is FoundVolumeRow { Volume.Partial: false };
        OpenFoundFileSystemButton.IsEnabled = FoundVolumesList.SelectedItem is FoundVolumeRow
        {
            Volume: { Partial: false, FileSystem: FoundFileSystem.Ntfs },
        };
    }

    private void FoundVolumesList_MouseDoubleClick(object sender, MouseButtonEventArgs e) => OpenFoundVolume_Click(sender, e);

    private void OpenFoundVolume_Click(object sender, RoutedEventArgs e)
    {
        if (Selected is { } s && FoundVolumesList.SelectedItem is FoundVolumeRow row)
        {
            _ = OpenFoundVolumeAsync(s, row.Volume);
        }
    }

    /// <summary>
    /// Abre un volumen encontrado como origen independiente y lo muestra en el visor. Un volumen
    /// parcial no se puede abrir; uno que depende del desplazamiento detectado exige confirmación.
    /// </summary>
    internal async Task<SourceEntry?> OpenFoundVolumeAsync(SourceEntry parent, FoundVolume v)
    {
        if (parent.Search is not { } task || parent.SearchResult is not { } r)
        {
            return null;
        }
        if (v.Partial)
        {
            Log(Loc.F("Log_VolumePartial", v.Number));
            return null;
        }
        var applyShift = false;
        if (v.RequiresShift)
        {
            var sectors = (r.ShiftBytes ?? 0) / r.SectorSize;
            var answer = MessageBox.Show(this,
                Loc.F("Shift_VolumeQuestion", sectors, v.Number, v.DeclaredStart, v.StartLba),
                Loc.T("Shift_Title"), MessageBoxButton.YesNo, MessageBoxImage.Question, MessageBoxResult.No);
            if (answer != MessageBoxResult.Yes)
            {
                Log(Loc.F("Log_VolumeShiftDeclined", v.Number));
                return null;
            }
            applyShift = true;
        }
        try
        {
            var src = await Task.Run(() => task.OpenVolume(v.Index, applyShift));
            var entry = new SourceEntry(src, parent.Detected, parent.ForcedRaw,
                Loc.F("Source_FoundVolumeLabel", parent.FileName, v.Number, v.FileSystem.Label(), v.StartLba, v.EndLba), parent.Tolerant);
            AddSource(entry);
            Log(Loc.F("Log_FoundVolumeOpened", v.Number, src.Description, v.Indicators, v.Confidence.Label()));
            return entry;
        }
        catch (EngineException ex)
        {
            ShowError(Loc.T("Error_OpenFoundVolume"), ex);
            return null;
        }
    }

    // ---------- Visor de sectores ----------

    /// <summary>Lee y muestra la página que empieza en <paramref name="lba"/>; ajusta al rango válido.</summary>
    internal async Task<bool> ShowSectorAsync(ulong lba)
    {
        if (Selected is not { } s)
        {
            return false;
        }
        var total = s.Info.SectorCount;
        if (total == 0)
        {
            SetHexMessage(Loc.T("Viewer_NoFullSector"));
            SectorStatesPanel.Children.Clear();
            SectorInfoText.Text = "";
            return false;
        }
        lba = Math.Min(lba, total - 1);
        var count = (uint)Math.Min(PageSectors, total - lba);
        var request = Interlocked.Increment(ref _pageRequest);
        try
        {
            var fills = _settings;
            var page = await Task.Run(() => s.Source.ReadSectorsMapped(lba, count, retries: 1,
                badFill: fills.BadFill, skipFill: fills.SkipFill));
            if (request != _pageRequest || Selected != s)
            {
                return false; // llegó una petición más reciente
            }
            var ss = s.Info.SectorSize;
            var untrusted = RenderPage(lba, count, ss, page, fills);
            HexView.ScrollToHome();
            s.CurrentLba = lba;
            LbaBox.Text = lba.ToString(CultureInfo.InvariantCulture);
            _syncingScroll = true;
            try
            {
                LbaScrollBar.Value = lba;
            }
            finally
            {
                _syncingScroll = false;
            }
            var endLba = lba + count - 1;
            var states = count == 1 ? $" · {page.States[0].Label()}" : untrusted > 0 ? Loc.F("Viewer_UntrustedCount", untrusted) : "";
            SectorInfoText.Text = (count == 1
                ? Loc.F("Viewer_Info_One", lba, total - 1, lba * ss, ss)
                : Loc.F("Viewer_Info_Many", lba, endLba, total - 1, lba * ss, count, ss)) + states;
            UntrustedBanner.Visibility = untrusted > 0 ? Visibility.Visible : Visibility.Collapsed;
            UntrustedBannerText.Text = untrusted > 0
                ? Loc.F("Banner_Untrusted", untrusted, count, fills.BadFill, fills.SkipFill)
                : "";
            PositionText.Text = $"LBA {lba:N0} / {total - 1:N0}";
            return true;
        }
        catch (EngineException ex)
        {
            Log(Loc.F("Log_ReadError", lba, ex.Status, ex.Message));
            SetHexMessage(Loc.F("Viewer_ReadError", lba, ex.Message));
            SectorStatesPanel.Children.Clear();
            return false;
        }
    }

    // ---------- Colores por estado y patrones de relleno ----------

    /// <summary>Ancho de página del volcado: cabe una línea de volcado completa sin ajuste.</summary>
    private const double HexPageWidth = 760;

    private static SolidColorBrush RgbBrush(uint rgb)
    {
        var b = new SolidColorBrush(Color.FromRgb((byte)(rgb >> 16), (byte)(rgb >> 8), (byte)rgb));
        b.Freeze();
        return b;
    }

    /// <summary>
    /// Fondo y texto de un estado. Con un tema de alto contraste se usan solo colores del sistema: los
    /// sectores no fiables, con los de resaltado; el resto, con los de la ventana (el texto los distingue).
    /// </summary>
    private static (Brush Background, Brush Foreground) StateBrushes(SectorState state)
    {
        if (SystemParameters.HighContrast)
        {
            return state.IsTrustworthy()
                ? (SystemColors.WindowBrush, SystemColors.WindowTextBrush)
                : (SystemColors.HighlightBrush, SystemColors.HighlightTextBrush);
        }
        var st = SectorStatePalette.For(state, ThemeManager.IsDark);
        return (RgbBrush(st.Background), RgbBrush(st.Foreground));
    }

    /// <summary>
    /// Sustituye el contenido del visor. Se reutiliza siempre el mismo <see cref="FlowDocument"/>: el
    /// proveedor de UI Automation del control (TextPattern) queda ligado al documento inicial.
    /// </summary>
    private void SetHexBlocks(IEnumerable<Block> blocks, string plainText)
    {
        var doc = HexView.Document;
        doc.PagePadding = new Thickness(2);
        doc.PageWidth = HexPageWidth;
        doc.Blocks.Clear();
        doc.Blocks.AddRange(blocks.ToList());
        _hexText = plainText;
    }

    /// <summary>Muestra un mensaje en el visor en lugar de un volcado.</summary>
    private void SetHexMessage(string message) => SetHexBlocks([new Paragraph(new Run(message))], message);

    /// <summary>
    /// Compone el volcado de la página: un bloque por sector con el color de su estado, la cabecera con el
    /// estado en texto y, en los no fiables, la advertencia de relleno con el patrón en uso y una barra
    /// lateral gruesa. Rellena también la fila de estados por sector. Devuelve los sectores no fiables.
    /// </summary>
    private int RenderPage(ulong lba, uint count, uint ss, MappedSectors page, UserSettings fills)
    {
        var blocks = new List<Block>();
        var text = new StringBuilder();
        var untrusted = 0;
        SectorStatesPanel.Children.Clear();
        SectorStatesPanel.Children.Add(new TextBlock
        {
            Text = count == 1 ? Loc.T("Viewer_State") : Loc.T("Viewer_States"),
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(0, 0, 6, 2),
        });
        ((TextBlock)SectorStatesPanel.Children[0]).SetResourceReference(TextBlock.ForegroundProperty, "MutedBrush");
        for (uint i = 0; i < count; i++)
        {
            var sectorLba = lba + i;
            var offset = sectorLba * ss;
            var state = page.States[i];
            var trusted = state.IsTrustworthy();
            var (bg, fg) = StateBrushes(state);
            var para = new Paragraph
            {
                Background = bg,
                Foreground = fg,
                BorderBrush = fg,
                BorderThickness = new Thickness(trusted ? 1 : 6, 0, 0, 0),
                Padding = new Thickness(trusted ? 8 : 3, 2, 2, 2),
                Margin = new Thickness(0, 0, 0, 3),
            };
            var header = Loc.F("Viewer_SectorHeader", sectorLba, offset, state.Label());
            para.Inlines.Add(new Bold(new Run(header)));
            text.Append(header).Append('\n');
            if (!trusted)
            {
                // Nunca se presenta el relleno como si fueran datos del origen.
                untrusted++;
                var pattern = state == SectorState.Skipped ? fills.SkipFill : fills.BadFill;
                var warning = Loc.F("Viewer_UntrustedWarning", pattern.Describe());
                para.Inlines.Add(new LineBreak());
                para.Inlines.Add(new Bold(new Run(warning)));
                text.Append(warning).Append('\n');
            }
            var dump = HexDump.Format(page.Data.AsSpan((int)(i * ss), (int)ss), offset);
            text.Append(dump);
            foreach (var line in dump.TrimEnd('\n').Split('\n'))
            {
                para.Inlines.Add(new LineBreak());
                para.Inlines.Add(new Run(line));
            }
            blocks.Add(para);
            SectorStatesPanel.Children.Add(StateChip(
                string.Create(CultureInfo.CurrentCulture, $"LBA {sectorLba:N0}: {SectorStatePalette.For(state).Tag}"),
                "SectorState" + sectorLba.ToString(CultureInfo.InvariantCulture), state));
        }
        SetHexBlocks(blocks, text.ToString());
        return untrusted;
    }

    /// <summary>Etiqueta con el color de un estado; el texto lo nombra (no depende solo del color).</summary>
    private static Border StateChip(string text, string automationId, SectorState state)
    {
        var (bg, fg) = StateBrushes(state);
        var label = new TextBlock
        {
            Text = text,
            Foreground = fg,
            FontWeight = state.IsTrustworthy() ? FontWeights.Normal : FontWeights.Bold,
        };
        AutomationProperties.SetAutomationId(label, automationId);
        AutomationProperties.SetHelpText(label, state.Label());
        return new Border
        {
            Background = bg,
            BorderBrush = fg,
            BorderThickness = new Thickness(state.IsTrustworthy() ? 1 : 2),
            Padding = new Thickness(4, 1, 4, 1),
            Margin = new Thickness(0, 0, 4, 2),
            Child = label,
        };
    }

    /// <summary>Leyenda de colores por estado y patrones de relleno en uso.</summary>
    private void BuildLegend()
    {
        while (StateLegend.Children.Count > 1)
        {
            StateLegend.Children.RemoveAt(1);
        }
        foreach (var state in SectorStatePalette.AllStates)
        {
            StateLegend.Children.Add(StateChip(SectorStatePalette.For(state).Tag, "Legend" + state, state));
        }
        var fills = new TextBlock
        {
            Text = Loc.F("Legend_Fills", _settings.BadFill.Describe(), _settings.SkipFill.Describe()),
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(6, 0, 0, 2),
        };
        fills.SetResourceReference(TextBlock.ForegroundProperty, "MutedBrush");
        AutomationProperties.SetAutomationId(fills, "FillPatternsText");
        StateLegend.Children.Add(fills);
    }

    /// <summary>Al activar o desactivar un tema de alto contraste se recomponen la leyenda y la página.</summary>
    private void SystemParameters_Changed(object? sender, System.ComponentModel.PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(SystemParameters.HighContrast))
        {
            Dispatcher.BeginInvoke(() =>
            {
                BuildLegend();
                if (Selected is { } s)
                {
                    _ = ShowSectorAsync(s.CurrentLba);
                }
            });
        }
    }

    /// <summary>
    /// Herramientas → Patrones de relleno. El cuadro se abre de forma asíncrona para que el menú (y los
    /// clientes de UI Automation) no queden bloqueados mientras está abierto.
    /// </summary>
    private void FillPatterns_Click(object sender, RoutedEventArgs e) =>
        Dispatcher.BeginInvoke(ShowFillPatternsDialog);

    private void ShowFillPatternsDialog()
    {
        var dlg = new FillPatternsDialog(_settings) { Owner = this };
        if (dlg.ShowDialog() != true || dlg.Result is not { } patterns)
        {
            return;
        }
        var chosen = _settings with { BadFill = patterns.BadFill, SkipFill = patterns.SkipFill };
        try
        {
            _settingsStore.Save(chosen);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or ArgumentException)
        {
            Log(Loc.F("Log_SettingsSaveFailed", ex.Message));
            MessageBox.Show(this, Loc.F("Settings_SaveFailed", ex.Message), AppName,
                MessageBoxButton.OK, MessageBoxImage.Warning);
            return;
        }
        _settings = chosen;
        Log(Loc.F("Log_FillPatternsSaved", chosen.BadFill.Describe(), chosen.SkipFill.Describe()));
        BuildLegend();
        if (Selected is { } s)
        {
            _ = ShowSectorAsync(s.CurrentLba);
        }
    }


    private void Navigate(Func<SourceEntry, ulong> target)
    {
        if (Selected is { } s)
        {
            _ = ShowSectorAsync(target(s));
        }
    }

    private void PrevSector_Executed(object sender, ExecutedRoutedEventArgs e) =>
        Navigate(s => s.CurrentLba >= PageSectors ? s.CurrentLba - PageSectors : 0);

    private void NextSector_Executed(object sender, ExecutedRoutedEventArgs e) =>
        Navigate(s => s.CurrentLba + PageSectors < s.Info.SectorCount ? s.CurrentLba + PageSectors : s.CurrentLba);

    private void FirstSector_Executed(object sender, ExecutedRoutedEventArgs e) => Navigate(_ => 0);

    private void LastSector_Executed(object sender, ExecutedRoutedEventArgs e) =>
        Navigate(s => s.Info.SectorCount == 0 ? 0 : s.Info.SectorCount - 1);

    private void GoToSector_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        if (Selected is not { } s || s.Info.SectorCount == 0)
        {
            return;
        }
        var dlg = new InputNumberDialog(Loc.T("GoTo_SectorTitle"), Loc.T("GoTo_SectorPrompt"), 0, s.Info.SectorCount - 1, s.CurrentLba) { Owner = this };
        if (dlg.ShowDialog() == true)
        {
            MainTabs.SelectedItem = SectorsTab;
            _ = ShowSectorAsync(dlg.Value);
        }
    }

    private void GoToOffset_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        if (Selected is not { } s || s.Info.SectorCount == 0)
        {
            return;
        }
        var max = s.Info.SectorCount * s.Info.SectorSize - 1;
        var dlg = new InputNumberDialog(Loc.T("GoTo_OffsetTitle"), Loc.T("GoTo_OffsetPrompt"), 0, max,
            s.CurrentLba * s.Info.SectorSize) { Owner = this };
        if (dlg.ShowDialog() == true)
        {
            var lba = dlg.Value / s.Info.SectorSize;
            Log(Loc.F("Log_GoToOffset", dlg.Value, lba, dlg.Value % s.Info.SectorSize));
            MainTabs.SelectedItem = SectorsTab;
            _ = ShowSectorAsync(lba);
        }
    }

    private void GoLba_Click(object sender, RoutedEventArgs e) => GoToTypedLba();

    private void LbaBox_KeyDown(object sender, KeyEventArgs e)
    {
        if (e.Key == Key.Enter)
        {
            GoToTypedLba();
            e.Handled = true;
        }
    }

    private void GoToTypedLba()
    {
        if (Selected is not { } s)
        {
            return;
        }
        if (!HexDump.TryParseNumber(LbaBox.Text, out var lba) || lba >= s.Info.SectorCount)
        {
            StatusText.Text = Loc.F("Status_InvalidLba", s.Info.SectorCount == 0 ? 0 : s.Info.SectorCount - 1);
            System.Media.SystemSounds.Beep.Play();
            return;
        }
        StatusText.Text = Loc.T("Main_Status_Ready");
        _ = ShowSectorAsync(lba);
    }

    private void PageSizeBox_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (IsLoaded && Selected is { } s)
        {
            LbaScrollBar.LargeChange = Math.Max(1, PageSectors);
            LbaScrollBar.ViewportSize = Math.Max(1, PageSectors);
            _ = ShowSectorAsync(s.CurrentLba);
        }
    }

    /// <summary>
    /// Barra de posición: recorre todo el origen sin cargarlo (solo se lee la página visible; las
    /// peticiones superadas por otras más recientes se descartan).
    /// </summary>
    private void LbaScrollBar_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (_syncingScroll || Selected is not { } s || s.Info.SectorCount == 0)
        {
            return;
        }
        var lba = (ulong)Math.Clamp(Math.Round(e.NewValue), 0, s.Info.SectorCount - 1);
        if (lba != s.CurrentLba)
        {
            _ = ShowSectorAsync(lba);
        }
    }

    private void Window_PreviewKeyDown(object sender, KeyEventArgs e)
    {
        if (Selected is null || MainTabs.SelectedItem != SectorsTab || Keyboard.FocusedElement is TextBox { Name: nameof(LbaBox) })
        {
            return;
        }
        if (e.Key == Key.PageUp && Keyboard.Modifiers == ModifierKeys.None)
        {
            Commands.PrevSector.Execute(null, this);
            e.Handled = true;
        }
        else if (e.Key == Key.PageDown && Keyboard.Modifiers == ModifierKeys.None)
        {
            Commands.NextSector.Execute(null, this);
            e.Handled = true;
        }
    }

    private void HexView_PreviewKeyDown(object sender, KeyEventArgs e) => Window_PreviewKeyDown(sender, e);

    private void CopyHex_Executed(object sender, ExecutedRoutedEventArgs e)
    {
        if (!string.IsNullOrEmpty(_hexText))
        {
            Clipboard.SetText(_hexText);
            Log(Loc.T("Log_HexCopied"));
        }
    }

    // ---------- Comprobaciones: hashes ----------

    private void ShowChecksTab_Click(object sender, RoutedEventArgs e) => MainTabs.SelectedItem = ChecksTab;

    private HashAlgorithms SelectedAlgorithms()
    {
        var a = HashAlgorithms.None;
        if (AlgCrc32.IsChecked == true) a |= HashAlgorithms.Crc32;
        if (AlgMd5.IsChecked == true) a |= HashAlgorithms.Md5;
        if (AlgSha1.IsChecked == true) a |= HashAlgorithms.Sha1;
        if (AlgSha256.IsChecked == true) a |= HashAlgorithms.Sha256;
        return a;
    }

    private async void HashStart_Click(object sender, RoutedEventArgs e)
    {
        var s = Selected;
        if (s is null)
        {
            MessageBox.Show(this, Loc.T("Checks_NoSource"), AppName, MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }
        var algs = SelectedAlgorithms();
        if (algs == HashAlgorithms.None)
        {
            MessageBox.Show(this, Loc.T("Checks_NoAlgorithm"), AppName, MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }
        string? db = null;
        if (RecordJob.IsChecked == true)
        {
            var dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "MemRescue");
            Directory.CreateDirectory(dir);
            db = Path.Combine(dir, "memrescue-work.mrdb");
        }
        await RunHashAsync(s, algs, db);
    }

    private void HashCancel_Click(object sender, RoutedEventArgs e)
    {
        _hashCts?.Cancel();
        Log(Loc.T("Log_HashCancelRequested"));
    }

    internal async Task<IReadOnlyList<(HashAlgorithms Alg, string Hex)>?> RunHashAsync(SourceEntry s, HashAlgorithms algs, string? db)
    {
        HashStartButton.IsEnabled = false;
        HashCancelButton.IsEnabled = true;
        HashResults.Clear();
        HashProgress.Value = 0;
        _hashCts = new CancellationTokenSource();
        var started = DateTime.Now;
        Log(Loc.F("Log_HashStart", algs, s.FileName, db is null ? "" : Loc.F("Log_HashRecorded", db)));
        try
        {
            using var task = s.Source.StartHash(algs, db);
            var progress = new Progress<TaskProgress>(p =>
            {
                HashProgress.Value = p.Fraction;
                HashProgressText.Text = Loc.F("Checks_HashProgress", p.Fraction, p.Done, p.Total);
            });
            var state = await task.WaitAsync(progress, _hashCts.Token);
            if (state == EngineTaskState.Cancelled)
            {
                Log(Loc.T("Log_HashCancelled"));
                HashProgressText.Text = Loc.T("Checks_Cancelled");
                return null;
            }
            if (state == EngineTaskState.Failed)
            {
                task.GetResult(algs); // lanza EngineException con el motivo
            }
            var results = new List<(HashAlgorithms, string)>();
            foreach (var a in new[] { HashAlgorithms.Crc32, HashAlgorithms.Md5, HashAlgorithms.Sha1, HashAlgorithms.Sha256 })
            {
                if (algs.HasFlag(a))
                {
                    results.Add((a, task.GetResult(a)));
                }
            }
            HashResults.Text = string.Join(Environment.NewLine, results.Select(r => $"{r.Item1,-7} {r.Item2}"));
            Log(Loc.F("Log_HashDone", (DateTime.Now - started).TotalSeconds));
            return results;
        }
        catch (EngineException ex)
        {
            Log(Loc.F("Log_HashError", ex.Status, ex.Message));
            HashProgressText.Text = Loc.F("Checks_Error", ex.Message);
            return null;
        }
        finally
        {
            HashStartButton.IsEnabled = true;
            HashCancelButton.IsEnabled = false;
        }
    }

    // ---------- Comprobaciones: legibilidad ----------

    private async void VerifyStart_Click(object sender, RoutedEventArgs e)
    {
        if (Selected is not { } s)
        {
            MessageBox.Show(this, Loc.T("Checks_NoSource"), AppName, MessageBoxButton.OK, MessageBoxImage.Information);
            return;
        }
        var retries = uint.Parse(((ComboBoxItem)RetriesBox.SelectedItem).Content.ToString()!, CultureInfo.InvariantCulture);
        var jump = ulong.Parse(((ComboBoxItem)JumpBox.SelectedItem).Content.ToString()!, CultureInfo.InvariantCulture);
        var ignoreAll = IgnoreErrorsBox.IsChecked == true;
        int[] skipCodes = [];
        if (!ignoreAll && !ErrorCodeList.TryParse(SkipCodesBox.Text, out skipCodes, out var codeError))
        {
            MessageBox.Show(this, codeError, AppName, MessageBoxButton.OK, MessageBoxImage.Warning);
            return;
        }
        await RunVerifyAsync(s, retries, jump, ReadBackBox.IsChecked == true && jump > 0, skipCodes, ignoreAll);
    }

    /// <summary>Con «ignorar todos los errores», la lista de códigos no tiene efecto.</summary>
    private void IgnoreErrorsBox_Changed(object sender, RoutedEventArgs e) =>
        SkipCodesBox.IsEnabled = IgnoreErrorsBox.IsChecked != true;

    private void VerifyCancel_Click(object sender, RoutedEventArgs e)
    {
        _verifyCts?.Cancel();
        Log(Loc.T("Log_VerifyCancelRequested"));
    }

    internal async Task<VerifyReport?> RunVerifyAsync(SourceEntry s, uint retries, ulong jump = 0, bool readBack = false,
        IReadOnlyCollection<int>? skipCodes = null, bool ignoreAll = false)
    {
        var policy = ignoreAll ? Loc.T("Verify_Policy_IgnoreAll")
            : skipCodes is { Count: > 0 } ? Loc.F("Verify_Policy_SkipCodes", ErrorCodeList.Format(skipCodes))
            : null;
        VerifyStartButton.IsEnabled = false;
        VerifyCancelButton.IsEnabled = true;
        VerifyResults.Clear();
        VerifyProgress.Value = 0;
        _verifyCts = new CancellationTokenSource();
        var started = DateTime.Now;
        Log(Loc.F("Log_VerifyStart", s.FileName, s.Info.SectorCount, retries,
            jump > 0 ? Loc.F("Log_VerifyJump", jump, readBack ? Loc.T("Log_VerifyReadBack") : "") : "",
            policy is null ? "" : Loc.F("Log_VerifyPolicy", policy)));
        try
        {
            using var task = s.Source.StartVerify(retries: retries, jumpSectors: jump, readBack: readBack,
                skipErrorCodes: skipCodes, ignoreAllErrors: ignoreAll);
            var progress = new Progress<TaskProgress>(p =>
            {
                VerifyProgress.Value = p.Fraction;
                VerifyProgressText.Text = Loc.F("Checks_VerifyProgress", p.Fraction, p.Done, p.Total);
            });
            var state = await task.WaitAsync(progress, _verifyCts.Token);
            if (state == EngineTaskState.Cancelled)
            {
                Log(Loc.T("Log_VerifyCancelled"));
                VerifyProgressText.Text = Loc.T("Checks_CancelledFeminine");
                return null;
            }
            var r = task.GetReport();
            var sb = new StringBuilder();
            sb.AppendLine(Loc.F("Verify_Trustworthy", r.SectorsTrustworthy, r.SectorsRequested));
            sb.AppendLine(Loc.F("Verify_Read", r.SectorsRead));
            sb.AppendLine(Loc.F("Verify_Recovered", r.SectorsRecovered));
            sb.AppendLine(Loc.F("Verify_Sparse", r.SectorsSparse));
            sb.AppendLine(Loc.T("Verify_UntrustedHeader"));
            sb.AppendLine(Loc.F("Verify_Unreadable", r.SectorsUnreadable));
            sb.AppendLine(Loc.F("Verify_Skipped", r.SectorsSkipped));
            sb.AppendLine(Loc.F("Verify_Retries", r.RetryReads));
            if (policy is not null)
            {
                sb.AppendLine(Loc.F("Verify_Policy", policy));
                sb.AppendLine(Loc.F("Verify_Omitted", r.OmittedErrors));
            }
            foreach (var c in r.ErrorCodes)
            {
                sb.AppendLine(Loc.F("Verify_ErrorCode", c.Code, c.Sectors));
            }
            foreach (var b in r.UntrustedRanges)
            {
                sb.AppendLine(Loc.F("Verify_Range", b.Lba, b.Lba + b.Count - 1, b.Count, b.State.Label()));
            }
            if (r.RangesTruncated)
            {
                sb.AppendLine(Loc.T("Verify_Truncated"));
            }
            VerifyResults.Text = sb.ToString();
            Log(Loc.F("Log_VerifyDone", (DateTime.Now - started).TotalSeconds, r.SectorsUnreadable, r.SectorsSkipped));
            return r;
        }
        catch (EngineException ex)
        {
            Log(Loc.F("Log_VerifyError", ex.Status, ex.Message));
            VerifyProgressText.Text = Loc.F("Checks_Error", ex.Message);
            return null;
        }
        finally
        {
            VerifyStartButton.IsEnabled = true;
            VerifyCancelButton.IsEnabled = false;
        }
    }

    // ---------- Otros ----------

    private void ToggleLog_Click(object sender, RoutedEventArgs e)
    {
        var show = LogMenuItem.IsChecked;
        LogRow.Height = show ? new GridLength(120) : new GridLength(0);
        LogSplitter.Visibility = show ? Visibility.Visible : Visibility.Collapsed;
        LogList.Visibility = show ? Visibility.Visible : Visibility.Collapsed;
    }

    private void About_Click(object sender, RoutedEventArgs e) =>
        MessageBox.Show(this,
            Loc.F("About_Text", typeof(MainWindow).Assembly.GetName().Version, Engine.EngineVersion, Engine.AbiVersion),
            Loc.T("About_Title"), MessageBoxButton.OK, MessageBoxImage.Information);

    private void Exit_Click(object sender, RoutedEventArgs e) => Close();

    // ---------- Autodiagnóstico (--selftest) ----------

    private async void OnContentRendered(object? sender, EventArgs e)
    {
        if (App.SelfTest is not { } st)
        {
            return;
        }
        var lines = new List<string>
        {
            "OK",
            $"window_title={Title}",
            $"engine_version={Engine.EngineVersion}",
            $"abi_version={Engine.AbiVersion}",
        };
        try
        {
            if (st.Image is not null)
            {
                var entry = await OpenImageAsync(st.Image, st.SectorSize, interactive: false);
                if (entry is null)
                {
                    lines[0] = "ERROR";
                    lines.Add("open_image=failed");
                }
                else
                {
                    lines.Add($"format={entry.Info.Format}");
                    lines.Add($"image_size={entry.Info.SizeBytes}");
                    lines.Add($"sector_size={entry.Info.SectorSize}");
                    lines.Add($"image_sectors={entry.Info.SectorCount}");
                    if (await ShowSectorAsync(st.ReadLba))
                    {
                        var sector = entry.Source.ReadSectors(st.ReadLba, 1);
                        lines.Add($"lba{st.ReadLba}_hex16={Convert.ToHexString(sector, 0, 16)}");
                        lines.Add($"viewer_first_line={_hexText.Split('\n')[1]}");
                    }
                    else
                    {
                        lines[0] = "ERROR";
                        lines.Add("read_lba=failed");
                    }
                    var r = await RunHashAsync(entry, HashAlgorithms.Sha256 | HashAlgorithms.Crc32, null);
                    if (r is null)
                    {
                        lines[0] = "ERROR";
                        lines.Add("hash=failed");
                    }
                    else
                    {
                        lines.AddRange(r.Select(x => $"{x.Alg.ToString().ToLowerInvariant()}={x.Hex}"));
                    }
                    var v = await RunVerifyAsync(entry, 1);
                    if (v is null)
                    {
                        lines[0] = "ERROR";
                        lines.Add("verify=failed");
                    }
                    else
                    {
                        lines.Add($"verify_ok={v.SectorsRead + v.SectorsRecovered}");
                        lines.Add($"verify_sparse={v.SectorsSparse}");
                        lines.Add($"verify_bad={v.SectorsUnreadable}");
                        lines.Add($"verify_skipped={v.SectorsSkipped}");
                    }
                    MainTabs.SelectedItem = SectorsTab;
                    await Dispatcher.InvokeAsync(() => { }, System.Windows.Threading.DispatcherPriority.Background);
                }
            }
        }
        catch (Exception ex)
        {
            lines[0] = "ERROR";
            lines.Add($"exception={ex.GetType().Name}: {ex.Message}");
        }
        if (st.Screenshot is not null)
        {
            SaveScreenshot(st.Screenshot);
            lines.Add($"screenshot={st.Screenshot}");
        }
        await File.WriteAllLinesAsync(st.Output, lines);
        Close();
    }

    /// <summary>Renderiza el contenido de la ventana a PNG (independiente del DPI del llamador).</summary>
    private void SaveScreenshot(string path)
    {
        UpdateLayout();
        var root = (FrameworkElement)Content;
        var dpi = System.Windows.Media.VisualTreeHelper.GetDpi(this);
        var bmp = new System.Windows.Media.Imaging.RenderTargetBitmap(
            (int)Math.Ceiling(root.ActualWidth * dpi.DpiScaleX), (int)Math.Ceiling(root.ActualHeight * dpi.DpiScaleY),
            dpi.PixelsPerInchX, dpi.PixelsPerInchY, System.Windows.Media.PixelFormats.Pbgra32);
        bmp.Render(root);
        var enc = new System.Windows.Media.Imaging.PngBitmapEncoder();
        enc.Frames.Add(System.Windows.Media.Imaging.BitmapFrame.Create(bmp));
        using var fs = File.Create(path);
        enc.Save(fs);
    }
}
