param([Parameter(Mandatory=$true)][string]$Executable)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type -AssemblyName System.Windows.Forms
$root = Split-Path -Parent $PSScriptRoot
$Executable = (Resolve-Path -LiteralPath $Executable).Path
$testRoot = Join-Path $root 'target'
$null = New-Item -ItemType Directory -Path $testRoot -Force
$data = Join-Path $testRoot ('resize-e2e-' + [Guid]::NewGuid().ToString('N'))
$title = "Lira Clean Nativo $([char]0x2014) Redimensionar [--muted]"
$app = $null
$keepFailureArtifacts = $false

Add-Type -ReferencedAssemblies 'System.Windows.Forms.dll', 'System.Drawing.dll' -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class NativeResizeWindow {
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int Left; public int Top; public int Right; public int Bottom; }

    public sealed class WindowRect {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    public sealed class LogicalSize {
        public double Width;
        public double Height;
    }

    [DllImport("user32.dll")]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);

    [DllImport("user32.dll")]
    private static extern bool GetWindowRect(IntPtr window, out Rect rect);

    [DllImport("user32.dll")]
    private static extern bool GetClientRect(IntPtr window, out Rect rect);

    [DllImport("user32.dll")]
    private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool IsZoomed(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool ShowWindowAsync(IntPtr window, int command);

    public static void EnableDpiAwareness() {
        SetThreadDpiAwarenessContext(new IntPtr(-4));
    }

    public static WindowRect Bounds(IntPtr window) {
        Rect rect;
        if (!GetWindowRect(window, out rect)) { throw new InvalidOperationException("Nao foi possivel ler a janela."); }
        return new WindowRect { Left = rect.Left, Top = rect.Top, Right = rect.Right, Bottom = rect.Bottom };
    }

    public static void ResizeClient(IntPtr window, double logicalWidth, double logicalHeight) {
        const uint NoMove = 0x0002;
        const uint NoZOrder = 0x0004;
        const uint NoActivate = 0x0010;
        if (IsZoomed(window)) {
            ShowWindowAsync(window, 9);
            System.Threading.Thread.Sleep(100);
        }
        double scale = GetDpiForWindow(window) / 96.0;
        Rect outer;
        Rect client;
        if (!GetWindowRect(window, out outer) || !GetClientRect(window, out client)) {
            throw new InvalidOperationException("Nao foi possivel ler a area da janela.");
        }
        int frameWidth = (outer.Right - outer.Left) - client.Right;
        int frameHeight = (outer.Bottom - outer.Top) - client.Bottom;
        int width = (int)Math.Round(logicalWidth * scale) + frameWidth;
        int height = (int)Math.Round(logicalHeight * scale) + frameHeight;
        if (!SetWindowPos(window, IntPtr.Zero, outer.Left, outer.Top, width, height, NoMove | NoZOrder | NoActivate)) {
            throw new InvalidOperationException("Nao foi possivel redimensionar a janela.");
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput { public int X, Y; public uint Data, Flags, Time; public UIntPtr Extra; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Input { public uint Type; public MouseInput Mouse; }

    [DllImport("user32.dll")]
    private static extern bool ClientToScreen(IntPtr window, ref System.Drawing.Point point);

    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool SetCursorPos(int x, int y);

    [DllImport("user32.dll")]
    private static extern uint SendInput(uint count, ref Input input, int size);

    public static double Scale(IntPtr window) { return GetDpiForWindow(window) / 96.0; }

    public static void DragDivider(IntPtr window, int x1, int y1, int x2, int y2) {
        const uint LeftDown = 0x0002;
        const uint LeftUp = 0x0004;
        var prev = System.Windows.Forms.Cursor.Position;
        try {
            SetForegroundWindow(window);
            System.Threading.Thread.Sleep(120);
            SetCursorPos(x1, y1);
            System.Threading.Thread.Sleep(120);
            var down = new Input { Type = 0, Mouse = new MouseInput { Flags = LeftDown } };
            SendInput(1, ref down, Marshal.SizeOf(typeof(Input)));
            System.Threading.Thread.Sleep(100);
            for (int step = 1; step <= 10; step++) {
                SetCursorPos(x1 + (x2 - x1) * step / 10, y1 + (y2 - y1) * step / 10);
                System.Threading.Thread.Sleep(30);
            }
            System.Threading.Thread.Sleep(120);
            var up = new Input { Type = 0, Mouse = new MouseInput { Flags = LeftUp } };
            SendInput(1, ref up, Marshal.SizeOf(typeof(Input)));
            System.Threading.Thread.Sleep(250);
        } finally {
            SetCursorPos(prev.X, prev.Y);
        }
    }

    public static LogicalSize ClientSize(IntPtr window) {
        double scale = GetDpiForWindow(window) / 96.0;
        Rect client;
        if (!GetClientRect(window, out client)) {
            throw new InvalidOperationException("Nao foi possivel ler a area cliente.");
        }
        return new LogicalSize { Width = client.Right / scale, Height = client.Bottom / scale };
    }
}
'@

[NativeResizeWindow]::EnableDpiAwareness()

function Set-TestField([string]$Window, [string]$Name, [string]$Value) {
    $type = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit)
    $label = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
    $condition = [Windows.Automation.AndCondition]::new($type, $label)
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $windowElement = Find-Named $desktop $children $Window
        if ($windowElement) {
            $editor = $windowElement.FindFirst($descendants, $condition)
            $pattern = $null
            if ($editor -and $editor.Current.IsEnabled -and $editor.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)) {
                $pattern.SetValue($Value)
                do {
                    if ($pattern.Current.Value -ceq $Value) { return }
                    Start-Sleep -Milliseconds 80
                } while ([DateTime]::UtcNow -lt $deadline)
            }
        }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Campo '$Name' indisponivel em '$Window'."
}

function Get-AppHandle {
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $windowElement = Find-Named $desktop $children $title
        if ($windowElement -and $windowElement.Current.NativeWindowHandle -ne 0) {
            return [IntPtr]$windowElement.Current.NativeWindowHandle
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw '[--muted] Janela do aplicativo sem identificador nativo.'
}

function Set-LogicalClient([double]$Width, [double]$Height) {
    [NativeResizeWindow]::ResizeClient($handle, $Width, $Height)
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $size = [NativeResizeWindow]::ClientSize($handle)
        if ([Math]::Abs($size.Width - $Width) -le 2 -and [Math]::Abs($size.Height - $Height) -le 2) { return }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $deadline)
    throw ("[--muted] Redimensionamento nao aplicado: esperava {0}x{1}, recebi {2:N1}x{3:N1}." -f $Width, $Height, $size.Width, $size.Height)
}

function Assert-Inside([string]$Name) {
    $element = Wait-Control $title $Name
    $rect = $element.Current.BoundingRectangle
    $outer = [NativeResizeWindow]::Bounds($handle)
    if ($rect.IsEmpty -or $rect.Width -le 0 -or $rect.Height -le 0) {
        throw "[--muted] Controle '$Name' sem area visivel."
    }
    if ($rect.Left -lt $outer.Left - 2 -or $rect.Top -lt $outer.Top - 2 -or
        $rect.Right -gt $outer.Right + 2 -or $rect.Bottom -gt $outer.Bottom + 2) {
        throw ("[--muted] Controle '$Name' ficou fora da janela: ({0:N0},{1:N0})-({2:N0},{3:N0}) vs ({4},{5})-({6},{7})." -f
            $rect.Left, $rect.Top, $rect.Right, $rect.Bottom, $outer.Left, $outer.Top, $outer.Right, $outer.Bottom)
    }
    return $rect
}

try {
    $null = New-Item -ItemType Directory -Path $data
    $app = Start-Process -FilePath $Executable -ArgumentList @(
        '--nome', 'Redimensionar', '--mute-audio', '--fixture-audio',
        '--dados', ('"{0}"' -f $data)
    ) -PassThru -RedirectStandardError (Join-Path $data 'app.err.log')
    $null = Wait-Control $title 'Ainda sem mensagens'
    $handle = Get-AppHandle

    # A janela padrao (larga) mostra canais e mantem o rotulo completo de logs.
    $null = Wait-Control $title 'Canais de texto'
    $null = Wait-Control $title 'Enviar logs'
    $null = Wait-Absent $title 'Mostrar canais'

    # O relato original: a janela precisa encolher ate o minimo compacto.
    Set-LogicalClient 390 480
    $compact = [NativeResizeWindow]::ClientSize($handle)
    if ($compact.Width -ge 600 -or $compact.Width -lt 386) {
        throw ("[--muted] Janela compacta fora do esperado: {0:N1} px logicos." -f $compact.Width)
    }
    $null = Wait-Control $title 'Mostrar canais'
    $null = Wait-Absent $title 'Canais de texto'
    $null = Wait-Absent $title 'Copiar convite'
    foreach ($name in @('Mostrar canais', 'Mensagem', 'Enviar mensagem', 'Editar perfil', 'Logs')) {
        $null = Assert-Inside $name
    }

    Set-TestField $title 'Mensagem' 'Teste compacto'
    Click-Control $title 'Enviar mensagem'
    $null = Wait-Control $title 'Redimensionar: Teste compacto'

    Click-Control $title 'Mostrar canais'
    $null = Wait-Control $title 'Ocultar canais'
    $null = Wait-Control $title 'Canais de texto'
    $null = Wait-Control $title 'Copiar convite'
    foreach ($name in @('Ocultar canais', 'Canais de texto', 'Copiar convite', 'Mensagem', 'Enviar mensagem')) {
        $null = Assert-Inside $name
    }

    Click-Control $title 'Ocultar canais'
    $null = Wait-Control $title 'Mostrar canais'
    $null = Wait-Absent $title 'Canais de texto'
    $null = Wait-Absent $title 'Copiar convite'

    # Ao voltar para uma janela larga, canais e rotulos completos retornam.
    Set-LogicalClient 900 650
    $null = Wait-Control $title 'Canais de texto'
    $null = Wait-Control $title 'Copiar convite'
    $null = Wait-Control $title 'Enviar logs'
    $null = Wait-Control $title 'Redimensionar: Teste compacto'
    $null = Wait-Absent $title 'Mostrar canais'
    foreach ($name in @('Canais de texto', 'Copiar convite', 'Enviar logs', 'Mensagem', 'Enviar mensagem')) {
        $null = Assert-Inside $name
    }

    # Arrasta a divisoria da barra lateral para mais larga e depois mais estreita,
    # confirmando que o painel fica onde o usuario soltou sem voltar/derivar.
    $scale = [NativeResizeWindow]::Scale($handle)
    $attBefore = (Wait-Control $title 'Enviar arquivo').Current.BoundingRectangle
    $dividerY = [int](($attBefore.Top + $attBefore.Bottom) / 2 - 200 * $scale)
    $dividerX = [int]($attBefore.Left - 20 * $scale)
    $widerX = [int]($dividerX + 90 * $scale)
    [NativeResizeWindow]::DragDivider($handle, $dividerX, $dividerY, $widerX, $dividerY)
    Start-Sleep -Milliseconds 350
    $attWider = (Wait-Control $title 'Enviar arquivo').Current.BoundingRectangle
    $deltaWider = ($attWider.Left - $attBefore.Left) / $scale
    if ($deltaWider -lt 55 -or $deltaWider -gt 115) {
        throw ("[--muted] Barra lateral nao manteve a largura apos alargar: delta={0:N1}px." -f $deltaWider)
    }
    $newDividerX = [int]($attWider.Left - 20 * $scale)
    $narrowerX = [int]($newDividerX - 100 * $scale)
    [NativeResizeWindow]::DragDivider($handle, $newDividerX, $dividerY, $narrowerX, $dividerY)
    Start-Sleep -Milliseconds 350
    $attNarrower = (Wait-Control $title 'Enviar arquivo').Current.BoundingRectangle
    $deltaNarrower = ($attWider.Left - $attNarrower.Left) / $scale
    if ($deltaNarrower -lt 55) {
        throw ("[--muted] Barra lateral nao encolheu ou voltou a posicao anterior: delta={0:N1}px." -f $deltaNarrower)
    }

    Write-Output '[--muted] Janela redimensionada de larga para compacta e de volta para larga sem cortar controles.'
    Write-Output '[--muted] Barra lateral redimensionada para mais larga e mais estreita mantendo a posicao escolhida.'
    Write-Output '[--muted] Modo compacto: envio de mensagem, alternancia de canais e retorno ao layout largo passaram.'
} catch {
    $failure = $_
    $keepFailureArtifacts = $true
    try {
        $window = Find-Named $desktop $children $title
        if ($window) {
            $dump = @($window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) | ForEach-Object {
                "UI: {0} [{1}] enabled={2} bounds={3}" -f $_.Current.Name, $_.Current.ControlType.ProgrammaticName, $_.Current.IsEnabled, $_.Current.BoundingRectangle
            })
            $dump | Set-Content -LiteralPath (Join-Path $data 'ui.txt') -Encoding UTF8
            $dump | Write-Output
        }
    } catch { Write-Warning '[--muted] A arvore de acessibilidade mudou durante a coleta da falha.' }
    Write-Warning "[--muted] Evidencias da falha preservadas em $data"
    throw $failure
} finally {
    Close-Prototype $app
    if (!$keepFailureArtifacts -and (Test-Path -LiteralPath $data)) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        $target = (Resolve-Path -LiteralPath $testRoot).Path.TrimEnd('\') + '\'
        if ($resolved.StartsWith($target, [StringComparison]::OrdinalIgnoreCase)) { Remove-Item -LiteralPath $resolved -Recurse -Force }
    }
}
