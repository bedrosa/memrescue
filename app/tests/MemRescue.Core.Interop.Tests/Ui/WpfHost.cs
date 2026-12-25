using System.Windows;
using System.Windows.Threading;

namespace MemRescue.Core.Interop.Tests.Ui;

/// <summary>
/// Hilo STA único con la aplicación WPF real cargada (sus recursos, temas y textos) para las pruebas de interfaz
/// en proceso. Todo lo que toca objetos WPF se ejecuta en ese hilo con <see cref="Run"/>.
/// </summary>
internal static class WpfHost
{
    private static readonly Lazy<Dispatcher> Host = new(Start, LazyThreadSafetyMode.ExecutionAndPublication);

    /// <summary>Directorio de preferencias de estas pruebas: nunca el perfil real del usuario.</summary>
    public static string SettingsDirectory { get; } =
        Path.Combine(Path.GetTempPath(), "memrescue-wpf-tests-" + Environment.ProcessId.ToString(System.Globalization.CultureInfo.InvariantCulture));

    private static Dispatcher Start()
    {
        Directory.CreateDirectory(SettingsDirectory);
        Environment.SetEnvironmentVariable(SettingsStore.DirectoryVariable, SettingsDirectory);
        Dispatcher? dispatcher = null;
        Exception? failure = null;
        using var ready = new ManualResetEventSlim();
        var thread = new Thread(() =>
        {
            try
            {
                var app = new App { ShutdownMode = ShutdownMode.OnExplicitShutdown };
                app.InitializeComponent();
                dispatcher = Dispatcher.CurrentDispatcher;
            }
            catch (Exception ex)
            {
                failure = ex;
            }
            finally
            {
                ready.Set();
            }
            if (failure is null)
            {
                Dispatcher.Run();
            }
        })
        {
            IsBackground = true,
            Name = "WPF tests",
        };
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        ready.Wait();
        return dispatcher ?? throw new InvalidOperationException("No se pudo iniciar el anfitrión WPF de las pruebas.", failure);
    }

    /// <summary>Cerrojo que serializa las pruebas que cambian el idioma o el tema globales.</summary>
    public static object Gate { get; } = new();

    public static void Run(Action action)
    {
        lock (Gate)
        {
            Host.Value.Invoke(action);
        }
    }

    public static T Run<T>(Func<T> func)
    {
        lock (Gate)
        {
            return Host.Value.Invoke(func);
        }
    }
}
