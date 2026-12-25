# Interfaz: idiomas, temas y pistas

Issue #99 (M10); PARIDAD UX-06, UX-07 y UX-08; decisión en ADR-043. Código en `app/src/MemRescue`
(`Localization/`, `Themes/`, `Resources/`, `MainWindow.Preferences.cs`) y en
`app/src/MemRescue.Core.Interop` (`InteropText.cs`, `Resources/`).

## Idiomas

- **Idiomas**: español (neutro, `NeutralLanguage = es`) e inglés (ensamblado satélite `en`). Cualquier
  texto o clave que falte en inglés cae al español; una clave inexistente se muestra como `[[Clave]]`
  (las pruebas lo detectan).
- **Recursos**:
  - `app/src/MemRescue/Resources/Strings.resx` y `Strings.en.resx`: textos de las ventanas, menús,
    mensajes, registro de actividad y pistas. Claves `Área_Detalle` (`Menu_`, `Fs_`, `Recover_`,
    `Dlg_`, `Log_`, `Hint_`...).
  - `app/src/MemRescue.Core.Interop/Resources/InteropStrings.resx` y `.en.resx`: etiquetas de estados y
    enumeraciones del motor (estados de sector, de entradas NTFS y del árbol virtual, recuperabilidad,
    confianza, esquemas) y mensajes de la capa de interop.
- **Uso**: en XAML, `{l:Tr Clave}` (enlace al indexador de `Loc.Instance`, que se refresca al cambiar
  de idioma); en C#, `Loc.T("Clave")` y `Loc.F("Clave", args)` (formato compuesto con la cultura
  regional actual para los números); en la capa de interop, `InteropText.Get/Format`. Los textos con
  formato llevan los mismos huecos `{n}` en los dos idiomas.
- **Elección**: preferencia `language` = `system` (por defecto), `es` o `en`. Con `system` se usa el
  idioma de la interfaz de Windows si es español o inglés (cualquier variante regional) y el español
  en otro caso.
- **Cambio en caliente**: menú *Ventanas → Idioma*. Se aplica sin reiniciar: los textos enlazados se
  refrescan solos y la ventana rehace los que compone en código (estado, leyenda, vistas del origen
  seleccionado, árbol de recuperación conservando las marcas, comandos). Lo ya escrito en el registro
  de actividad queda en el idioma en que se escribió.
- **Límites**: las descripciones que devuelve el motor (por ejemplo «RAW (sector a sector)») y los
  mensajes de error del motor siguen en español hasta que el motor tenga textos por idioma; las
  descripciones de orígenes abiertos (rangos, particiones) se componen al abrirlos y conservan su
  idioma. La CLI no cambia.
- **Sesión**: `MemRescue.exe --lang es|en` fuerza el idioma solo para esa ejecución (no se guarda);
  lo usan las pruebas de UI Automation, que comprueban textos en español.

## Temas

- **Temas propios**: claro (`Themes/Light.xaml`) y oscuro (`Themes/Dark.xaml`), sin paquetes de
  terceros, más un tema de **contraste alto** que toma los colores del sistema cuando Windows lo
  tiene activo (manda sobre la preferencia).
- **Estructura**: `App.Resources` combina la paleta (posición 0, se sustituye al cambiar de tema) y
  `Themes/Controls.xaml` (plantillas y estilos de los controles con `DynamicResource`). Las paletas
  definen los mismos pinceles con nombre (`WindowBackgroundBrush`, `WindowTextBrush`, `MutedBrush`,
  `HeadingBrush`, `SelectionBrush`, pancartas, pistas y estados) y redefinen los colores de sistema
  de WPF para los controles sin plantilla propia.
- **Elección**: preferencia `theme` = `system` (por defecto), `light` o `dark`. Con `system` se sigue
  *Modo de aplicación* de Windows (`HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`,
  valor `AppsUseLightTheme`, solo lectura) y se vuelve a aplicar cuando el usuario lo cambia. La
  barra de título usa el modo oscuro de DWM en el tema oscuro.
- **Cambio en caliente**: menú *Ventanas → Tema*; `--theme light|dark` lo fuerza para una sesión.
- **Colores de estado**: `StatusIntactBrush` (íntegro), `StatusUnverifiedBrush` (íntegro no
  verificable), `StatusDeletedBrush` (borrado), `StatusPartialBrush` (parcial),
  `StatusOverwrittenBrush` (sobrescrito) y `StatusUnavailableBrush` (sin datos, no disponible,
  cifrado o registro dañado). Se usan en la lista de ficheros y en el árbol de recuperación; el
  texto del estado acompaña siempre al color, que nunca es la única señal. El visor de sectores
  mantiene su paleta propia (`SectorStatePalette`) con variante oscura.

Contraste comprobado por `ThemeContrastTests` con la fórmula de WCAG 2.x en los dos temas:

| Par | Mínimo |
|---|---|
| Texto, texto secundario, error, cabeceras, selección, pancartas y pistas sobre su fondo | 4,5:1 (AA) |
| Cada color de estado sobre el fondo de la ventana, de los controles y de los paneles | 4,5:1 (AA) |
| Dos colores de estado cualesquiera entre sí | ΔE (CIE76) ≥ 20 |
| Texto sobre fondo de cada estado de sector del visor | 7:1 (AAA) |
| Texto deshabilitado sobre la ventana | 3:1 |

## Pistas para principiantes

Una línea de ayuda al principio de cada pestaña principal (sectores, particiones, sistema de
archivos, recuperación y comprobaciones) que explica qué hace y qué es seguro. Preferencia
`show_hints` (por defecto `true`); se ocultan con *Ventanas → Mostrar pistas para principiantes*.

## Preferencias

En el fichero de preferencias del usuario (`settings.json`, versión 1; los campos nuevos son
opcionales y un fichero anterior sigue valiendo):

```json
{ "version": 1, "bad_fill": "BAD!", "skip_fill": "SKIP",
  "language": "system", "theme": "system", "show_hints": true }
```

Un valor desconocido de `language` o `theme` se trata como `system` con un aviso en el registro de
actividad, sin perder el resto de preferencias.

## Pruebas

En `MemRescue.Core.Interop.Tests` (las ejecuta la CI en cada cambio), carpeta `Ui/`:

- `LocalizationTests`: mismas claves en español e inglés, ningún texto vacío, mismos huecos de
  formato; toda clave citada existe y toda clave existente se usa; **ningún texto visible escrito a
  mano** en XAML (atributos `Title`, `Text`, `Content`, `Header`, `ToolTip`, `InputGestureText`,
  `AutomationProperties.Name/HelpText` y texto de elementos) ni en literales C# de la aplicación y de
  la capa de interop, salvo una lista corta y justificada (nombre del producto, algoritmos, atajos,
  códigos estables, siglas).
- `ThemeContrastTests`: los contrastes de la tabla anterior.
- `WindowLocalizationTests`: carga cada ventana (principal y los cinco diálogos) en español e inglés
  y en tema claro y oscuro sin claves sin texto y con los colores del tema; cambio de idioma, tema y
  pistas en caliente con la ventana abierta y su persistencia; resolución del idioma y del tema del
  sistema.
