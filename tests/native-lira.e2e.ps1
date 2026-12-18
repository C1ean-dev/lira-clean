param([string]$Executable, [switch]$CursorOnly, [switch]$UseMouse, [switch]$InternetOnly, [switch]$InternetAudioOnly, [switch]$MicrophoneOnly, [switch]$ContextOnly, [switch]$ReportsOnly, [switch]$HardwareVideo, [switch]$ScalableVideo)

$ErrorActionPreference = 'Stop'
if ($InternetAudioOnly) { $InternetOnly = $true }
if ($HardwareVideo) { $env:LIRA_TEST_H264 = '1' }
if ($ScalableVideo) { $env:LIRA_TEST_SVC = '1'; $InternetOnly = $true }
# npm can inherit the module path of a different PowerShell installation.
Import-Module (Join-Path $PSHOME 'Modules/Microsoft.PowerShell.Utility')
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) {
    $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe'
    if (!(Test-Path -LiteralPath $Executable)) { $Executable = Join-Path $root 'target\native-prototype\release\lira-native.exe' }
}
$Executable = (Resolve-Path -LiteralPath $Executable).Path
if ($ReportsOnly) {
    & (Join-Path $PSScriptRoot 'native-reports.e2e.ps1') -Executable $Executable -UseMouse:$UseMouse
    return
}
if ($ContextOnly) {
    & (Join-Path $PSScriptRoot 'native-context.e2e.ps1') -Executable $Executable
    return
}
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type -AssemblyName System.Windows.Forms

Add-Type -ReferencedAssemblies 'System.Windows.Forms.dll', 'System.Drawing.dll' -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

public static class NativeFilePicker {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wParam, string text);

    [DllImport("user32.dll")]
    private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll", EntryPoint = "SendMessageW")]
    private static extern IntPtr SendInputMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] private static extern bool IsWindowEnabled(IntPtr window);

    public static bool ParentReady(IntPtr parent, IntPtr dialog) {
        return parent != IntPtr.Zero && !IsWindowVisible(dialog) && IsWindowEnabled(parent);
    }

    public static bool WindowEnabled(IntPtr window) {
        return window != IntPtr.Zero && IsWindowEnabled(window);
    }

    public static bool SelectFile(IntPtr field, IntPtr open, string path) {
        const uint WM_SETTEXT = 0x000C;
        const uint BM_CLICK = 0x00F5;
        if (SendMessage(field, WM_SETTEXT, IntPtr.Zero, path) == IntPtr.Zero) return false;
        // The Windows save dialog caches its initial file name. Edit input
        // notifications commit the new value without moving the system cursor.
        SendInputMessage(field, 0x00B1, new IntPtr(-1), new IntPtr(-1)); // EM_SETSEL
        SendInputMessage(field, 0x0102, new IntPtr(' '), IntPtr.Zero); // WM_CHAR
        SendInputMessage(field, 0x0102, new IntPtr(8), IntPtr.Zero); // backspace
        Thread.Sleep(80);
        return PostMessage(open, BM_CLICK, IntPtr.Zero, IntPtr.Zero);
    }
}

public static class NativeTestWindow {
    [StructLayout(LayoutKind.Sequential)]
    private struct CursorInfo {
        public int Size;
        public int Flags;
        public IntPtr Handle;
        public int X;
        public int Y;
    }

    [DllImport("user32.dll")]
    private static extern bool GetCursorInfo(ref CursorInfo info);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr LoadCursor(IntPtr instance, IntPtr id);

    [DllImport("user32.dll")]
    private static extern bool SetCursorPos(int x, int y);

    [DllImport("user32.dll")]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);

    [DllImport("user32.dll")]
    private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);

    [DllImport("user32.dll")]
    public static extern bool IsZoomed(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool ShowWindowAsync(IntPtr window, int command);

    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput {
        public int X;
        public int Y;
        public uint Data;
        public uint Flags;
        public uint Time;
        public UIntPtr Extra;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Input {
        public uint Type;
        public MouseInput Mouse;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern uint SendInput(uint count, ref Input input, int size);

    [DllImport("user32.dll")]
    private static extern bool PostThreadMessage(uint thread, uint message, UIntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(Point point);

    [StructLayout(LayoutKind.Sequential)]
    private struct WindowRect {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct MonitorInfo {
        public int Size;
        public WindowRect Bounds;
        public WindowRect WorkArea;
        public uint Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Device;
    }

    private delegate bool MonitorCallback(IntPtr monitor, IntPtr dc, IntPtr bounds, IntPtr data);

    [DllImport("user32.dll")]
    private static extern bool EnumDisplayMonitors(IntPtr dc, IntPtr clip, MonitorCallback callback, IntPtr data);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern bool GetMonitorInfo(IntPtr monitor, ref MonitorInfo info);

    [DllImport("user32.dll")]
    private static extern bool GetWindowRect(IntPtr window, out WindowRect rect);

    [DllImport("user32.dll")]
    private static extern IntPtr MonitorFromWindow(IntPtr window, uint flags);

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr window);

    public sealed class WindowLayout {
        public Rectangle Bounds { get; set; }
        public Rectangle WorkArea { get; set; }
        public string Screen { get; set; }
        public uint Dpi { get; set; }
    }

    public static WindowLayout ReadLayout(IntPtr window) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            WindowRect rect;
            var info = new MonitorInfo { Size = Marshal.SizeOf(typeof(MonitorInfo)) };
            if (!GetWindowRect(window, out rect)
                || !GetMonitorInfo(MonitorFromWindow(window, 2), ref info)) {
                throw new InvalidOperationException("Não foi possível ler a geometria física da janela.");
            }
            return new WindowLayout {
                Bounds = Rectangle.FromLTRB(rect.Left, rect.Top, rect.Right, rect.Bottom),
                WorkArea = Rectangle.FromLTRB(info.WorkArea.Left, info.WorkArea.Top, info.WorkArea.Right, info.WorkArea.Bottom),
                Screen = info.Device,
                Dpi = GetDpiForWindow(window)
            };
        } finally {
            if (previous != IntPtr.Zero) { SetThreadDpiAwarenessContext(previous); }
        }
    }

    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr window);

    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();

    private static bool SendMouse(uint flags, int dx = 0) {
        var input = new Input { Mouse = new MouseInput { Flags = flags, X = dx } };
        return SendInput(1, ref input, Marshal.SizeOf(typeof(Input))) == 1;
    }

    public static void DragFiles(IntPtr window, int x, int y, string[] paths) {
        const uint LeftDown = 0x0002;
        const uint LeftUp = 0x0004;
        const uint Move = 0x0001;
        const uint KeepGeometryAndFocus = 0x0013;
        const uint ShowWindow = 0x0040;
        const uint WM_KEYDOWN = 0x0100;
        const uint VK_ESCAPE = 0x1B;
        var previousDpi = SetThreadDpiAwarenessContext(new IntPtr(-4));
        var previousCursor = Cursor.Position;
        try {
            SetWindowPos(window, new IntPtr(-1), 0, 0, 0, 0, KeepGeometryAndFocus);
            using (var source = new Form())
            using (var finished = new ManualResetEvent(false)) {
                source.Text = "Arquivos de teste [--muted]";
                source.StartPosition = FormStartPosition.Manual;
                source.FormBorderStyle = FormBorderStyle.FixedToolWindow;
                source.ClientSize = new Size(112, 50);
                source.TopMost = true;

                WindowRect receiver;
                GetWindowRect(window, out receiver);
                var screen = Screen.FromHandle(window).WorkingArea;
                int sourceX = receiver.Right + 16;
                if (sourceX + 120 > screen.Right) { sourceX = receiver.Left - 136; }
                if (sourceX < screen.Left) { sourceX = x - 155; }
                int sourceY = y - 30;
                source.Location = new Point(sourceX, sourceY);

                source.Show();
                SetWindowPos(source.Handle, new IntPtr(-1), sourceX, sourceY, 120, 70, ShowWindow);
                SetForegroundWindow(source.Handle);
                Thread.Sleep(120);
                Application.DoEvents();
                WindowRect rect;
                GetWindowRect(source.Handle, out rect);
                var start = new Point((rect.Left + rect.Right) / 2, (rect.Top + rect.Bottom) / 2);
                if (WindowFromPoint(start) != source.Handle) {
                    throw new InvalidOperationException("[--muted] A janela de origem do arraste está coberta.");
                }
                if (!MoveCursor(start.X, start.Y) || !SendMouse(LeftDown)) {
                    throw new InvalidOperationException("[--muted] O mouse não iniciou o arraste. Erro do Windows: " + Marshal.GetLastWin32Error());
                }
                Thread.Sleep(80);
                Application.DoEvents();
                uint dragThread = GetCurrentThreadId();
                bool reachedChat = false;
                var timedOut = false;
                var mouse = new Thread(() => {
                    Thread.Sleep(250);
                    MoveCursor(x - 3, y);
                    // Queue a mouse movement for OLE after positioning the cursor.
                    SendMouse(Move, 3);
                    Thread.Sleep(450);
                    reachedChat = WindowFromPoint(new Point(x, y)) == window;
                    if (!reachedChat) {
                        PostThreadMessage(dragThread, WM_KEYDOWN, new UIntPtr(VK_ESCAPE), IntPtr.Zero);
                    }
                    SendMouse(LeftUp);
                    if (!finished.WaitOne(3000)) {
                        timedOut = true;
                        PostThreadMessage(dragThread, WM_KEYDOWN, new UIntPtr(VK_ESCAPE), IntPtr.Zero);
                    }
                });
                mouse.Start();
                try {
                    source.DoDragDrop(new DataObject(DataFormats.FileDrop, paths), DragDropEffects.Copy);
                } finally {
                    finished.Set();
                    mouse.Join();
                }
                if (!reachedChat || timedOut) {
                    throw new InvalidOperationException("[--muted] O arraste não foi concluído sobre o chat.");
                }
            }
        } finally {
            SetWindowPos(window, new IntPtr(-2), 0, 0, 0, 0, KeepGeometryAndFocus);
            Cursor.Position = previousCursor;
            if (previousDpi != IntPtr.Zero) { SetThreadDpiAwarenessContext(previousDpi); }
        }
    }

    public static void Maximize(IntPtr window, bool maximized) {
        ShowWindowAsync(window, maximized ? 3 : 9);
    }
    public static bool CursorIs(int id) {
        var info = new CursorInfo { Size = Marshal.SizeOf(typeof(CursorInfo)) };
        return GetCursorInfo(ref info) && info.Flags == 1
            && info.Handle == LoadCursor(IntPtr.Zero, new IntPtr(id));
    }
    public static bool MoveCursor(int x, int y) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            return SetCursorPos(x, y);
        } finally {
            if (previous != IntPtr.Zero) { SetThreadDpiAwarenessContext(previous); }
        }
    }

    public static bool MoveAndResize(IntPtr window, string device, int inset) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            // Read the work area and position the window in the same DPI context.
            WindowRect? workArea = null;
            EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, (monitor, dc, bounds, data) => {
                var info = new MonitorInfo { Size = Marshal.SizeOf(typeof(MonitorInfo)) };
                if (!GetMonitorInfo(monitor, ref info) || info.Device != device) return true;
                workArea = info.WorkArea;
                return false;
            }, IntPtr.Zero);
            if (!workArea.HasValue) return false;
            var area = workArea.Value;
            return SetWindowPos(window, IntPtr.Zero, area.Left + inset, area.Top + inset,
                area.Right - area.Left - 2 * inset, area.Bottom - area.Top - 2 * inset, 0x0014);
        } finally {
            if (previous != IntPtr.Zero) { SetThreadDpiAwarenessContext(previous); }
        }
    }
}
'@

function Assert-HoverCursor([string]$Window, [string]$Name, [string]$Cursor) {
    $bounds = (Wait-Control $Window $Name).Current.BoundingRectangle
    if ($bounds.IsEmpty -or ![NativeTestWindow]::MoveCursor(
        [int]($bounds.Left + $bounds.Width / 2), [int]($bounds.Top + $bounds.Height / 2)
    )) {
        throw "[--muted] Não foi possível posicionar o mouse sobre '$Name'."
    }
    $cursorId = @{ Arrow = 32512; Text = 32513; Hand = 32649 }[$Cursor]
    Start-Sleep -Milliseconds 150
    $deadline = [DateTime]::UtcNow.AddSeconds(3)
    do {
        if ([NativeTestWindow]::CursorIs($cursorId)) { return }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Cursor esperado sobre '$Name' em '$Window': $Cursor."
}

function Test-HoverCursors([string]$Window) {
    $previous = [Windows.Forms.Cursor]::Position
    try {
        $null = Wait-Control $Window 'Selecionar microfone' -Enabled
        Assert-HoverCursor $Window 'Amizades do Lira' 'Hand'
        Assert-HoverCursor $Window 'Mensagem' 'Text'
        Assert-HoverCursor $Window '# geral' 'Hand'
        Assert-HoverCursor $Window 'Ativar microfone' 'Arrow'
        Assert-HoverCursor $Window 'Selecionar microfone' 'Hand'
        Click-Control $Window 'Selecionar microfone'
        Assert-HoverCursor $Window 'Microfone de teste' 'Hand'
        Click-Control $Window 'Selecionar microfone'
        Click-Control $Window 'Editar perfil'
        Assert-HoverCursor $Window 'Close window' 'Hand'
        Click-Control $Window 'Voz e áudio'
        Assert-HoverCursor $Window 'Volume da saída %' 'Hand'
        Assert-HoverCursor $Window 'Supressão de ruído RNNoise' 'Hand'
        Click-Control $Window 'Close window'
        Wait-Absent $Window 'Voz e áudio'
    } finally {
        [Windows.Forms.Cursor]::Position = $previous
    }
}

function Set-Field([string]$Window, [string]$Name, [string]$Value) {
    $scope = [Windows.Automation.TreeScope]::Descendants
    $type = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit
    )
    $label = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
    $condition = [Windows.Automation.AndCondition]::new($type, $label)
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $windowElement = Find-Named $desktop $children $Window
        if ($windowElement) {
            $editor = $windowElement.FindFirst($scope, $condition)
            $pattern = $null
            if ($editor -and $editor.Current.IsEnabled -and $editor.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)) {
                $pattern.SetValue($Value)
                do {
                    if ($pattern.Current.Value -ceq $Value) { return }
                    Start-Sleep -Milliseconds 100
                } while ([DateTime]::UtcNow -lt $deadline)
                throw "[--muted] Campo '$Name' não recebeu o texto em '$Window'."
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Campo editável '$Name' indisponível em '$Window'."
}

function Select-NativeFile([string]$Window, [string]$Button, [string]$Title, [string]$Path, [double]$TimeoutSeconds = 10) {
    $parentWindow = Find-Named $desktop $children $Window
    if (!$parentWindow) { $null = Wait-Control $Window $Button; $parentWindow = Find-Named $desktop $children $Window }
    if (!$parentWindow) { throw "[--muted] Janela '$Window' ausente antes do seletor de arquivos." }
    $parentHandle = [IntPtr]$parentWindow.Current.NativeWindowHandle
    Click-Control $Window $Button
    $automationId = [Windows.Automation.AutomationElement]::AutomationIdProperty
    $className = [Windows.Automation.AutomationElement]::ClassNameProperty
    $fileName = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.OrCondition]::new(
            [Windows.Automation.PropertyCondition]::new($automationId, '1148'),
            [Windows.Automation.PropertyCondition]::new($automationId, '1001')
        ),
        [Windows.Automation.PropertyCondition]::new($className, 'Edit')
    )
    $openButton = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.PropertyCondition]::new($automationId, '1'),
        [Windows.Automation.PropertyCondition]::new($className, 'Button')
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    do {
        $dialog = Find-Named $desktop $children $title
        if (!$dialog) {
            $dialog = Find-Named (Find-Named $desktop $children $Window) $descendants $title
        }
        if ($dialog) {
            $dialogHandle = [IntPtr]$dialog.Current.NativeWindowHandle
            $field = $dialog.FindFirst($descendants, $fileName)
            $open = $dialog.FindFirst($descendants, $openButton)
            if ($field -and $open -and [NativeFilePicker]::SelectFile(
                $field.Current.NativeWindowHandle, $open.Current.NativeWindowHandle, $Path
            )) {
                # BM_CLICK is queued asynchronously. A draft preview can be
                # visible through UIA while its native owner is still modal.
                $closedDeadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
                do {
                    if ([NativeFilePicker]::ParentReady($parentHandle, $dialogHandle)) { return }
                    Start-Sleep -Milliseconds 80
                } while ([DateTime]::UtcNow -lt $closedDeadline)
                throw "[--muted] O seletor '$Title' recebeu a confirmação, mas não fechou ou não liberou a janela '$Window'."
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] O seletor '$Title' não apresentou o campo de arquivo e o botão de confirmar."
}

function Select-AvatarFile([string]$Window, [string]$Path) {
    Select-NativeFile $Window 'Escolher avatar' 'Escolher arquivo de avatar' $Path
}

function Drop-ChatFiles([string]$Window, [string]$Target, [string[]]$Paths) {
    $bounds = (Wait-Control $Window $Target).Current.BoundingRectangle
    if ($bounds.IsEmpty) { throw "[--muted] O alvo '$Target' do arraste está fora da janela." }
    $windowHandle = (Find-Named $desktop $children $Window).Current.NativeWindowHandle
    [NativeTestWindow]::DragFiles(
        $windowHandle, [int]($bounds.Left + $bounds.Width / 2), [int]($bounds.Top + $bounds.Height / 2), $Paths
    )
}

function Test-ReceivedChatFile([string]$Source, [string]$Destination) {
    $name = [IO.Path]::GetFileName($Source)
    Select-NativeFile $nara "Salvar $name" 'Salvar arquivo do chat' $Destination
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    do {
        if (Test-Path -LiteralPath $Destination -PathType Leaf) {
            $null = Wait-Control $nara 'Arquivo salvo'
            if ((Get-FileHash -LiteralPath $Source).Hash -ne (Get-FileHash -LiteralPath $Destination).Hash) {
                throw "[--muted] '$name' chegou com conteúdo diferente."
            }
            return
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    $receiverWindow = Find-Named $desktop $children $nara
    if ($receiverWindow) {
        $states = $receiverWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
            ForEach-Object { if ($_.Current.Name -match 'arquivo|Arquivo|Salvando|recusado|transferência|corrompido|remetente') { $_.Current.Name } }
        Write-Warning ($states -join ' | ')
    }
    Get-ChildItem -Force -LiteralPath (Split-Path -Parent $Destination) -File | Select-Object Name,Length | Format-Table | Out-Host
    throw "[--muted] O chat não salvou '$name'."
}

function Wait-InternetControl([string]$Window, [string]$Name) {
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    do {
        $element = Find-Named (Find-Named $desktop $children $Window) $descendants $Name
        if ($element) { return $element }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $deadline)
    $windowRoot = Find-Named $desktop $children $Window
    if ($windowRoot) {
        $states = $windowRoot.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
            ForEach-Object { if ($_.Current.Name -match 'relay|diretamente|Buscando|Reconectando|Configure os') { $_.Current.Name } }
        Write-Warning ($states -join ' | ')
    }
    throw "[--muted] '$Name' não apareceu na conexão de internet de '$Window'."
}

function Set-MicrophoneGain([int]$Percent, [switch]$ToggleNoise) {
    Click-Control $mika 'Editar perfil'
    Click-Control $mika 'Voz e áudio'
    if ($ToggleNoise) { Click-Control $mika 'Supressão de ruído RNNoise' }
    $null = Wait-Control $mika 'Ganho do microfone %' -Enabled
    $window = Find-Named $desktop $children $mika
    $condition = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Slider)
    $slider = $window.FindAll($descendants, $condition) |
        Where-Object { $_.Current.Name -eq 'Ganho do microfone %' } | Select-Object -First 1
    if (!$slider) { throw '[--muted] Controle de ganho do microfone ausente.' }
    $range = $slider.GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern)
    $range.SetValue($Percent)
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ($range.Current.Value -ne $Percent) {
        if ([DateTime]::UtcNow -ge $deadline) { throw "[--muted] O ganho não mudou para $Percent%." }
        Start-Sleep -Milliseconds 80
    }
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Salvar configurações'
}

function Assert-ReceivedMicPeak([int]$Minimum, [int]$Maximum) {
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    $stable = 0
    $last = 'ausente'
    do {
        $window = Find-Named $desktop $children $nara
        if (!$window) {
            $stable = 0
            Start-Sleep -Milliseconds 150
            continue
        }
        $label = $window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
            Where-Object { $_.Current.Name -like 'Pico de voz de Mika:*' } | Select-Object -First 1
        if ($label.Current.Name -match '^Pico de voz de Mika: (\d+)%$') {
            $last = [int]$Matches[1]
            if ($last -ge $Minimum -and $last -le $Maximum) {
                if (++$stable -ge 3) {
                    Write-Output "[--muted] Pico recebido por Nara: $last%"
                    return
                }
            } else { $stable = 0 }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Pico da voz de Mika em Nara: $last. Esperado entre $Minimum% e $Maximum%."
}

function Test-MicrophoneSignal {
    Click-Control $mika 'Selecionar microfone'
    Click-Control $mika 'Microfone estéreo de teste'
    Wait-Absent $mika 'Entrada de áudio'
    Click-Control $mika 'Ativar microfone'
    $null = Wait-Control $mika 'Microfone ativo com RNNoise'
    # The steady 2 kHz probe is noise to RNNoise. Bypass it to check
    # that out-of-phase microphone channels no longer cancel in transit.
    Set-MicrophoneGain 100 -ToggleNoise
    $null = Wait-InternetControl $nara 'Voz de Mika recebida'
    # Measure decoded voice before playback, without reopening the microphone.
    Assert-ReceivedMicPeak 3 6
    Set-MicrophoneGain 200
    Assert-ReceivedMicPeak 25 40
    Set-MicrophoneGain 0
    Assert-ReceivedMicPeak 0 0
    Wait-Absent $nara 'Voz de Mika recebida'
    Set-MicrophoneGain 100
    Assert-ReceivedMicPeak 3 6
    Set-MicrophoneGain 100 -ToggleNoise
    Assert-ReceivedMicPeak 0 1
    # Use the real denoiser on quiet, voiced harmonics. The unprocessed
    # microphone peaks below 4%, even at the loudest part of the vowel.
    Click-Control $mika 'Selecionar microfone'
    Click-Control $mika 'Voz baixa de teste'
    Wait-Absent $mika 'Entrada de áudio'
    $null = Wait-Control $mika 'Microfone ativo com RNNoise'
    $null = Wait-InternetControl $nara 'Voz de Mika recebida'
    Assert-ReceivedMicPeak 6 18
    Set-MicrophoneGain 0
    Assert-ReceivedMicPeak 0 0
    Set-MicrophoneGain 100
    Assert-ReceivedMicPeak 6 18
    Click-Control $mika 'Silenciar microfone'
    $null = Wait-InternetControl $nara 'Microfone de Mika silenciado'
}

function Start-TestRelay([string]$Name, [string]$Peer = '', [string]$Listen = '/ip4/127.0.0.1/tcp/0') {
    $relayExecutable = Join-Path (Split-Path -Parent $Executable) 'lira-p2p-node.exe'
    $log = Join-Path $data "$Name.log"
    $arguments = @('--data', ('"{0}"' -f (Join-Path $data $Name)), '--listen', $Listen)
    if ($Peer) { $arguments += @('--bootstrap', $Peer) }
    $process = Start-Process -WindowStyle Hidden -FilePath $relayExecutable -ArgumentList $arguments -PassThru `
        -RedirectStandardOutput $log -RedirectStandardError (Join-Path $data "$Name.err")
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        if ($process.HasExited) { throw '[--muted] O nó público de teste encerrou antes de abrir a porta.' }
        $text = Get-Content -Raw -LiteralPath $log -ErrorAction SilentlyContinue
        if ($text -match '(/ip4/127\.0\.0\.1/tcp/\d+/p2p/[A-Za-z0-9]+)') {
            return [pscustomobject]@{ Process = $process; Address = $Matches[1] }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    Close-Prototype $process
    throw '[--muted] O nó público de teste não publicou seu endereço.'
}

function Test-InternetFileRecovery($Relay) {
    $large = Join-Path $data 'anexo de 100 MiB.bin'
    $chunk = [byte[]]::new(1024 * 1024)
    [Random]::new(101).NextBytes($chunk)
    $file = [IO.File]::Create($large)
    try { for ($index = 0; $index -lt 100; $index++) { $file.Write($chunk, 0, $chunk.Length) } }
    finally { $file.Dispose() }
    Select-NativeFile $mika 'Enviar arquivo' 'Escolher arquivo do chat' $large
    $null = Wait-InternetControl $nara 'Salvar anexo de 100 MiB.bin'
    $downloads = Join-Path $data 'downloads internet'
    $null = New-Item -ItemType Directory -Path $downloads
    $destination = Join-Path $downloads 'recebido.bin'
    Select-NativeFile $nara 'Salvar anexo de 100 MiB.bin' 'Salvar arquivo do chat' $destination
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    $partial = $null
    do {
        $partial = Get-ChildItem -Force -LiteralPath $downloads -File | ForEach-Object {
            try {
                $handle = [IO.File]::Open($_.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read,
                    ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
                try { $length = $handle.Length } finally { $handle.Dispose() }
                if ($length -gt 0 -and $length -lt 100 * 1024 * 1024) {
                    [pscustomobject]@{ FullName = $_.FullName; Length = $length }
                }
            } catch { }
        } | Select-Object -First 1
        if ($partial) { break }
        Start-Sleep -Milliseconds 10
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$partial) { throw '[--muted] Não foi observado um trecho parcial antes da queda do relay.' }
    $verifiedOffset = $partial.Length
    $Relay.Process.Kill()
    $Relay.Process.WaitForExit()
    Start-Sleep -Seconds 2
    $listen = $Relay.Address -replace '/p2p/.*$', ''
    $restarted = Start-TestRelay 'relay-dois' '' $listen
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(120)
        do {
            if (Test-Path -LiteralPath $destination) {
                $null = Wait-Control $nara 'Arquivo salvo'
                if ((Get-FileHash -LiteralPath $large).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
                    throw '[--muted] O SHA-256 do anexo retomado de 100 MiB não confere.'
                }
                Write-Host "[--muted] Anexo de 100 MiB retomado após queda do relay; trecho observado: $verifiedOffset bytes; SHA-256 conferido."
                return $restarted
            }
            if (Test-Path -LiteralPath $partial.FullName) {
                $handle = [IO.File]::Open($partial.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read,
                    ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
                try { $checkpointLength = $handle.Length } finally { $handle.Dispose() }
                if ($checkpointLength -lt $verifiedOffset) { throw '[--muted] A retomada descartou o trecho parcial recebido.' }
            }
            Start-Sleep -Milliseconds 200
        } while ([DateTime]::UtcNow -lt $deadline)
        throw '[--muted] O anexo de 100 MiB não foi retomado após a reconexão.'
    } catch { Close-Prototype $restarted.Process; throw }
}

function Test-InternetChat([string]$Window, [string]$Message) {
    Set-Field $Window 'Mensagem' $Message
    Click-Control $Window 'Enviar mensagem'
    $receiver = if ($Window -eq $mika) { $nara } else { $mika }
    $author = if ($Window -eq $mika) { 'Mika' } else { 'Nara' }
    $null = Wait-InternetControl $receiver "${author}: $Message"
}

function Copy-GroupInvite([string]$Window) {
    $previous = (Get-TestClipboardText)
    $null = Click-Control $Window 'Copiar convite'
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $link = (Get-TestClipboardText)
        if ($link -match '^lira://join/v[123]/' -and $link -cne $previous) { return $link }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw '[--muted] A interface não copiou o convite de internet.'
}

function Assert-NativeCaptureStarted([string]$Window) {
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    do {
        $rootWindow = Find-Named $desktop $children $Window
        if ($rootWindow) {
            $captureFailure = $rootWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                ForEach-Object { if ($_.Current.Name.StartsWith('Não foi possível capturar a fonte:')) { $_.Current.Name } } |
                Select-Object -First 1
            if ($captureFailure) { throw "[--muted] $captureFailure" }
            if (Find-Named $rootWindow $descendants 'Parar compartilhamento') { return }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] A captura não iniciou em '$Window'."
}

function Assert-ReceivedVideoRates([string]$Window) {
    $codec = if ($ScalableVideo) { 'VP9 SVC' } elseif ($HardwareVideo) { 'H\.264 High' } else { 'JPEG' }
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $rootWindow = Find-Named $desktop $children $Window
        if ($rootWindow) {
            $measured = $rootWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                Where-Object { $_.Current.Name -match "^$codec · [1-9][0-9]* × [1-9][0-9]* · [1-9][0-9]* FPS · [1-9][0-9]* kbps recebidos$" } |
                Select-Object -First 1
            if ($measured) {
                if (!$ScalableVideo -or (Find-Named $rootWindow $descendants 'Camadas temporais: base + adicional')) { return }
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] FPS e bitrate recebidos não apareceram nas estatísticas de '$Window'."
}

function Test-InternetSession {
    $relayOne = $null
    $relayTwo = $null
    $second = $null
    $previousClipboard = (Get-TestClipboardData)
    $invite = ''
    try {
        $relayOne = Start-TestRelay 'relay-um'
        $relayTwo = Start-TestRelay 'relay-dois' $relayOne.Address
        $privateKey = Join-Path $data 'catalogo-private.pem'
        $publicKey = Join-Path $data 'catalogo-public.txt'
        $catalogPath = Join-Path $data 'catalogo.json'
        $manifestPath = Join-Path $data 'manifesto.json'
        $configPath = Join-Path $data 'p2p-config.json'
        $signer = Join-Path $root 'scripts/sign-p2p-bootstrap.cjs'
        & node $signer keygen $privateKey $publicKey
        if ($LASTEXITCODE) { throw '[--muted] Falha ao gerar a chave do catálogo de teste.' }
        $catalog = @{ version = 1; revision = 1; expires = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() + 3600; nodes = @(
            @{ peer_id = ($relayOne.Address -split '/p2p/')[-1]; addresses = @($relayOne.Address); roles = @('bootstrap', 'relay') },
            @{ peer_id = ($relayTwo.Address -split '/p2p/')[-1]; addresses = @($relayTwo.Address); roles = @('bootstrap', 'relay') }
        ) }
        [IO.File]::WriteAllText($catalogPath, ($catalog | ConvertTo-Json -Depth 8))
        & node $signer sign $privateKey $catalogPath $manifestPath
        if ($LASTEXITCODE) { throw '[--muted] Falha ao assinar o catálogo de teste.' }
        $config = @{ public_key = [IO.File]::ReadAllText($publicKey).Trim(); manifest = ([IO.File]::ReadAllText($manifestPath) | ConvertFrom-Json) }
        [IO.File]::WriteAllText($configPath, ($config | ConvertTo-Json -Depth 8))
        $network = @('--mute-audio', '--fixture-audio', '--fixture-file-rate', '8388608', '--no-discovery', '--p2p-relay-only',
            '--p2p-config', ('"{0}"' -f $configPath))
        $script:app = Start-Process -FilePath $Executable -ArgumentList ($network + @('--nome', 'Mika', '--dados', ('"{0}"' -f (Join-Path $data 'mika')))) -PassThru `
            -RedirectStandardOutput (Join-Path $data 'mika.log') -RedirectStandardError (Join-Path $data 'mika.err')
        $second = Start-Process -FilePath $Executable -ArgumentList ($network + @('--nome', 'Nara', '--dados', ('"{0}"' -f (Join-Path $data 'nara')))) -PassThru `
            -RedirectStandardOutput (Join-Path $data 'nara.log') -RedirectStandardError (Join-Path $data 'nara.err')
        $null = Wait-Control $mika 'Ainda sem mensagens'
        $null = Wait-Control $nara 'Ainda sem mensagens'
        Click-Control $mika 'Criar grupo'
        Set-Field $mika 'Nome do grupo' 'Amigos na internet'
        Click-Control $mika 'Confirmar grupo'
        $invite = Copy-GroupInvite $mika
        Click-Control $nara 'Entrar com convite'
        Set-Field $nara 'Link de convite' 'grupo-local-antigo'
        Click-Control $nara 'Entrar'
        $null = Wait-Control $nara 'Convite de internet inválido.'
        Set-Field $nara 'Link de convite' 'lira://join/v1/AAAA'
        Click-Control $nara 'Entrar'
        $null = Wait-Control $nara 'Convite de internet inválido.'
        Set-Field $nara 'Link de convite' $invite
        Click-Control $nara 'Entrar'
        Click-Control $mika 'Conexão P2P'
        Click-Control $nara 'Conexão P2P'
        $null = Wait-InternetControl $mika 'Conectado via relay'
        $null = Wait-InternetControl $nara 'Conectado via relay'
        Test-InternetChat $mika 'Mensagem pelo convite de internet'
        if (!$InternetAudioOnly) {
            Select-NativeFile $mika 'Enviar arquivo' 'Escolher arquivo do chat' $binary
            $null = Wait-Control $mika 'Arquivo enviado'
            Test-ReceivedChatFile $binary (Join-Path $data 'internet recebido.bin')
        }
        Close-Prototype $relayOne.Process
        Start-Sleep -Seconds 7
        $null = Wait-InternetControl $mika 'Conectado via relay'
        $null = Wait-InternetControl $nara 'Conectado via relay'
        Test-InternetChat $nara 'Mensagem após a queda de um relay'
        if (!$InternetAudioOnly) {
            $relayTwo = Test-InternetFileRecovery $relayTwo | ForEach-Object {
                if ($_ -is [string]) { Write-Host $_ } else { $_ }
            }
        }
        Click-Control $mika 'Entrar na chamada'
        Click-Control $nara 'Entrar na chamada'
        $null = Wait-InternetControl $mika 'Chamada conectada · 1 pares'
        Wait-Absent $mika 'Ajudar a distribuir a live (usa upload)'
        Wait-Absent $nara 'Ajudar a distribuir a live (usa upload)'
        Test-MicrophoneSignal
        if (!$InternetAudioOnly) {
            foreach ($withAudio in @($false, $true)) {
                Click-Control $mika 'Compartilhar tela'
                Click-Control $mika 'Atualizar janelas'
                $null = Wait-Control $mika 'Tela 1'
                Click-Control $mika 'Janelas'
                Click-Control $mika 'Fonte nativa de teste'
                $null = Wait-Control $mika 'Prévia da fonte pronta'
                if ($withAudio) { Click-Control $mika 'Compartilhar áudio da fonte' }
                Click-Control $mika 'Iniciar compartilhamento'
                Assert-NativeCaptureStarted $mika
                $null = Wait-InternetControl $nara 'Tela de Mika'
                $null = Wait-InternetControl $nara 'Assistir à live'
                Wait-Absent $nara 'Tela cheia'
                Wait-Absent $nara 'Som da janela recebido'
                Click-Control $nara 'Assistir à live'
                $null = Wait-InternetControl $nara 'Tela cheia'
                Click-Control $nara 'i'
                if ($withAudio) {
                    $null = Wait-InternetControl $nara 'Som da janela recebido'
                    $null = Wait-Control $nara 'Relógio comum de áudio e vídeo'
                } else {
                    # Outlast the idle deadline on the unused audio track.
                    Start-Sleep -Seconds 6
                    Wait-Absent $nara 'Som da janela recebido'
                    Wait-Absent $nara 'Relógio comum de áudio e vídeo'
                    Wait-Absent $nara 'Reconectando à transmissão'
                }
                Assert-ReceivedVideoRates $nara
                Click-Control $nara 'Tela cheia'
                $null = Wait-Control $nara 'Sair da tela cheia'
                Click-Control $nara 'Sair da tela cheia'
                $null = Wait-Control $nara 'Tela cheia'
                Click-Control $mika 'Parar compartilhamento'
                Wait-Absent $nara 'Tela de Mika'
                Wait-Absent $nara 'Assistir à live'
            }
        }
        Close-Prototype $script:app
        $script:app = Start-Process -FilePath $Executable -ArgumentList ($network + @('--nome', 'Mika', '--dados', ('"{0}"' -f (Join-Path $data 'mika')))) -PassThru
        Click-Control $mika 'Amigos na internet'
        Start-Sleep -Seconds 7
        Test-InternetChat $mika 'Grupo recuperado do perfil'
        if ($InternetAudioOnly) { Write-Output '[--muted] Convite, DHT, relay TCP, chat, voz e persistência passaram. Este modo não valida anexos ou captura de tela.' }
        else { Write-Output '[--muted] Convite, DHT, relay TCP, chat, anexo autenticado, voz, tela com áudio e persistência passaram.' }
    } finally {
        Close-Prototype $second
        if ($relayOne) { Close-Prototype $relayOne.Process }
        if ($relayTwo) { Close-Prototype $relayTwo.Process }
        if ($invite) { Restore-TestClipboard $previousClipboard -IfText @($invite) }
    }
}

function Read-WindowLayout([string]$Window) {
    $element = Find-Named $desktop $children $Window
    [NativeTestWindow]::ReadLayout($element.Current.NativeWindowHandle)
}

function Move-TestWindow([string]$Window, $Screen, [int]$Inset) {
    $element = Find-Named $desktop $children $Window
    if (![NativeTestWindow]::MoveAndResize($element.Current.NativeWindowHandle, $Screen.DeviceName, $Inset)) {
        throw "[--muted] Não foi possível mover e redimensionar '$Window'."
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    $stableSince = $null
    do {
        $layout = Read-WindowLayout $Window
        $area = $layout.WorkArea
        $matches = $layout.Screen -eq $Screen.DeviceName -and
            [Math]::Abs($layout.Bounds.Left - ($area.Left + $Inset)) -le 2 -and
            [Math]::Abs($layout.Bounds.Top - ($area.Top + $Inset)) -le 2 -and
            [Math]::Abs($layout.Bounds.Width - ($area.Width - 2 * $Inset)) -le 2 -and
            [Math]::Abs($layout.Bounds.Height - ($area.Height - 2 * $Inset)) -le 2
        if ($matches) {
            if (!$stableSince) { $stableSince = [DateTime]::UtcNow }
            if (([DateTime]::UtcNow - $stableSince).TotalMilliseconds -ge 300) { return $layout }
        } else {
            $stableSince = $null
            # A cross-monitor move can asynchronously apply WM_DPICHANGED and
            # resize again. Reapply the physical target after that transition.
            if (![NativeTestWindow]::MoveAndResize($element.Current.NativeWindowHandle, $Screen.DeviceName, $Inset)) {
                throw "[--muted] Não foi possível estabilizar '$Window' no monitor de teste."
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] '$Window' não assumiu a posição e o tamanho de teste."
}

function Assert-WindowLayout([string]$Window, $Expected) {
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $actual = Read-WindowLayout $Window
        $matches = $actual.Screen -eq $Expected.Screen
        foreach ($property in 'Left', 'Top', 'Width', 'Height') {
            $matches = $matches -and [Math]::Abs($actual.Bounds.$property - $Expected.Bounds.$property) -le 8
        }
        if ($matches) { return }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $deadline)
    @{ Window = $Window; Actual = $actual; Expected = $Expected } | ConvertTo-Json -Depth 5 |
        Set-Content -LiteralPath (Join-Path $data 'window-layout-failure.json') -Encoding UTF8
    throw "[--muted] '$Window' reabriu em $($actual.Screen) $($actual.Bounds) DPI=$($actual.Dpi), esperado $($Expected.Screen) $($Expected.Bounds) DPI=$($Expected.Dpi). Medidas em pixels físicos."
}

function Wait-WindowMaximized([string]$Window, [bool]$Expected) {
    $handle = (Find-Named $desktop $children $Window).Current.NativeWindowHandle
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        if ([NativeTestWindow]::IsZoomed($handle) -eq $Expected) { return }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] '$Window' não assumiu o estado de maximização esperado."
}

$mika = 'Lira Clean Nativo — Mika [--muted]'
$nara = 'Lira Clean Nativo — Nara [--muted]'
$testRoot = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path
$data = Join-Path $testRoot ('lira-native-e2e-' + [Guid]::NewGuid().ToString('N'))
$app = $null
$source = $null
$keepFailureArtifacts = $false
$appArguments = @('--duas-contas', '--mute-audio', '--fixture-audio', '--dados', ('"{0}"' -f $data))
$avatarPng = Join-Path $data 'avatar.png'
$avatarGif = Join-Path $data 'avatar.gif'
$binary = Join-Path $data 'dados de teste.bin'
$previousClipboard = if (!$MicrophoneOnly) { Get-TestClipboardData }
$sharedInvite = ''
try {
    $null = New-Item -ItemType Directory -Path $data
    if ($UseMouse -or $CursorOnly) {
        Write-Output '[--muted] Este modo move o ponteiro do Windows durante o teste.'
    }
    if ($MicrophoneOnly) {
        $app = Start-Process -FilePath $Executable -ArgumentList $appArguments -PassThru
        $null = Wait-Control $mika 'Ainda sem mensagens'
        $null = Wait-Control $nara 'Ainda sem mensagens'
        Click-Control $mika 'Entrar na chamada'
        Click-Control $nara 'Entrar na chamada'
        $null = Wait-InternetControl $mika 'Chamada conectada · 1 pares'
        Test-MicrophoneSignal
        Write-Output '[--muted] Microfone estéreo, ganho, RNNoise e silêncio passaram.'
        return
    }
    if ($CursorOnly) {
        $app = Start-Process -FilePath $Executable -ArgumentList @(
            '--nome', 'Mika', '--mute-audio', '--fixture-audio', '--dados', ('"{0}"' -f $data)
        ) -PassThru
        $null = Wait-Control $mika 'Ainda sem mensagens'
        Test-HoverCursors $mika
        Write-Output '[--muted] Cursores da interface nativa passaram.'
        return
    }
    [IO.File]::WriteAllBytes($avatarPng, [Convert]::FromBase64String('iVBORw0KGgoAAAANSUhEUgAAAAwAAAAMCAIAAADZF8uwAAAAF0lEQVR4nGN8L6bAQAgwEVQxqmgAggAAEVsBPdCPoaoAAAAASUVORK5CYII='))
    [IO.File]::WriteAllBytes($avatarGif, [Convert]::FromBase64String('R0lGODlhDAAMAIEAAO8WIAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAIwAAACwAAAAADAAMAAAIFgABCBxIsKDBgwgTKlzIsKHDhxARBgQAIfkEASMAAQAsAAAAAAwADACBHzj5AAAAAAAAAAAACBYAAQgcSLCgwYMIEypcyLChw4cQEQYEADs='))
    $payload = [byte[]]::new(192 * 1024)
    [Random]::new(42).NextBytes($payload)
    [IO.File]::WriteAllBytes($binary, $payload)
    $source = Start-Process -FilePath $Executable -ArgumentList '--fonte-teste', '--mute-audio' -PassThru
    $null = Wait-Control 'Fonte nativa de teste' 'Imagem em movimento'
    if ($InternetOnly) {
        Test-InternetSession
        return
    }
    $app = Start-Process -FilePath $Executable -ArgumentList $appArguments -PassThru
    $null = Wait-Control $mika 'Ainda sem mensagens'
    $null = Wait-Control $nara 'Ainda sem mensagens'
    Click-Control $mika 'Usuários do grupo'
    Click-Control $nara 'Usuários do grupo'
    $null = Wait-Control $mika 'Adicionar Nara'
    $null = Wait-Control $nara 'Adicionar Mika'
    Click-Control $mika 'Usuários do grupo'
    Click-Control $nara 'Usuários do grupo'
    Wait-Absent $mika 'Adicionar Nara'
    Wait-Absent $nara 'Adicionar Mika'
    $null = Wait-Control $mika 'Convite do grupo'
    $null = Wait-Control $mika 'Copiar convite' -Enabled
    $null = Wait-Control $nara 'Copiar convite' -Enabled
    Wait-Absent $mika 'Copiar código'
    $null = Wait-Control $mika '0/500'
    if ($UseMouse) { Test-HoverCursors $nara }
    $rail = (Wait-Control $mika 'Amizades do Lira').Current.BoundingRectangle
    $channel = (Wait-Control $mika '# geral').Current.BoundingRectangle
    $profile = (Wait-Control $mika 'Mika').Current.BoundingRectangle
    $gear = (Wait-Control $mika 'Editar perfil').Current.BoundingRectangle
    if ($profile.Left -ge $rail.Right -or $gear.Right -le $channel.Left -or $profile.Top -le $rail.Bottom) {
        throw '[--muted] A barra do perfil deve ficar abaixo das duas colunas laterais.'
    }

    Click-Control $mika 'Selecionar microfone'
    $null = Wait-Control $mika 'Selecionado: Padrão do sistema'
    Click-Control $mika 'Microfone de teste'
    Wait-Absent $mika 'Entrada de áudio'
    Click-Control $mika 'Selecionar microfone'
    $null = Wait-Control $mika 'Selecionado: Microfone de teste'
    Click-Control $mika 'Selecionar microfone'
    Click-Control $mika 'Selecionar saída de áudio'
    Click-Control $mika 'Headset de teste'
    Wait-Absent $mika 'Saída de áudio'
    Click-Control $mika 'Selecionar saída de áudio'
    $null = Wait-Control $mika 'Selecionado: Headset de teste'
    Click-Control $mika 'Selecionar saída de áudio'

    Click-Control $mika 'Tema · Noite'
    Click-Control $mika 'Tema · Dia'
    Click-Control $mika 'Tema · Natureza'
    $null = Wait-Control $mika 'Tema · Noite'
    if ($UseMouse) {
        Drop-ChatFiles $mika 'Ainda sem mensagens' @($avatarGif, $binary)
        $null = Wait-Control $mika 'Arquivos enviados'
        Test-ReceivedChatFile $avatarGif (Join-Path $data 'gif recebido.gif')
        Test-ReceivedChatFile $binary (Join-Path $data 'dados do canal.bin')
    }
    Set-Field $mika 'Mensagem' 'Teste pelo P2P nativo'
    $null = Wait-Control $mika '21/500'
    Click-Control $mika 'Enviar mensagem'
    $null = Wait-Control $mika 'Mika: Teste pelo P2P nativo'
    $null = Wait-Control $nara 'Mika: Teste pelo P2P nativo'
    Wait-Absent $nara 'Ainda sem mensagens'
    Select-NativeFile $mika 'Enviar arquivo' 'Escolher arquivo do chat' $avatarPng
    $null = Wait-Control $mika 'Arquivo enviado'
    Test-ReceivedChatFile $avatarPng (Join-Path $data 'imagem recebida.png')
    $link = 'https://example.com/lira?arquivo=1'
    Set-Field $mika 'Mensagem' "Veja $link"
    Click-Control $mika 'Enviar mensagem'
    $anchor = Wait-Control $nara $link -Enabled
    $invoke = $null
    if (!$anchor.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$invoke)) {
        throw '[--muted] O link recebido não oferece ação para abrir.'
    }

    Click-Control $mika 'Editar perfil'
    $null = Wait-Control $mika 'Seu perfil'
    Click-Control $mika 'Voz e áudio'
    $null = Wait-Control $mika 'Entrada de áudio'
    $null = Wait-Control $mika 'Supressão de ruído RNNoise'
    Click-Control $mika 'Seu perfil'
    Click-Control $mika 'Em foco'
    Click-Control $mika 'Atividade'
    $null = Wait-Control $mika 'Status · Em foco'
    Click-Control $mika 'Mural'
    $null = Wait-Control $mika 'Mostrando 10 de 64 jogos'
    Click-Control $mika 'Carregar mais jogos'
    $null = Wait-Control $mika 'Mostrando 20 de 64 jogos'
    Click-Control $mika 'Competitivo'
    Set-Field $mika 'Buscar jogo' 'valorant'
    $null = Wait-Control $mika 'Mostrando 1 de 1 jogos'
    Click-Control $mika 'VALORANT'
    $null = Wait-Control $mika '1/16'
    Click-Control $mika 'Editar estilo'
    Set-Field $mika 'Identificador' 'mika.clean'
    Set-Field $mika 'Pronomes' 'ela/dela'
    Click-Control $mika 'Editar estilo'
    Set-Field $mika 'Nota privada' 'Somente para Mika'
    Set-Field $mika 'Descrição' 'Perfil editado pela janela nativa'
    Select-AvatarFile $mika $avatarPng
    $null = Wait-Control $mika 'Avatar de Mika'
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Salvar configurações'
    $null = Wait-Control $mika 'Avatar de Mika'

    $null = Wait-Control $mika '• Em foco'
    Click-Control $mika 'Editar perfil'
    Click-Control $mika 'No mural'
    $null = Wait-Control $mika 'Mostrando 1 de 1 jogos'
    Click-Control $mika 'VALORANT'
    $null = Wait-Control $mika 'Nenhum jogo no mural.'
    Click-Control $mika 'Disponível'
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Salvar configurações'
    $null = Wait-Control $mika '• Disponível'

    Click-Control $mika 'Criar grupo'
    Wait-Absent $mika 'Código do grupo'
    Wait-Absent $mika 'Grupo pela internet'
    Set-Field $mika 'Nome do grupo' 'Grupo nativo'
    Click-Control $mika 'Confirmar grupo'
    $null = Wait-Control $mika 'Grupo nativo'
    $beforeJoin = 'Mensagem antes da entrada de Nara'
    Set-Field $mika 'Mensagem' $beforeJoin
    $null = Wait-Control $mika "$($beforeJoin.Length)/500"
    Click-Control $mika 'Enviar mensagem'
    $null = Wait-Control $mika "Mika: $beforeJoin"
    $null = Wait-Control $mika 'Só neste nó'
    $sharedInvite = Copy-GroupInvite $mika
    Click-Control $nara 'Entrar com convite'
    Wait-Absent $nara 'Nome do grupo'
    Set-Field $nara 'Link de convite' 'grupo-nativo'
    Click-Control $nara 'Entrar'
    $null = Wait-Control $nara 'Convite de internet inválido.'
    Set-Field $nara 'Link de convite' $sharedInvite
    Click-Control $nara 'Entrar'
    $null = Wait-Control $nara 'Grupo nativo'
    $null = Wait-Control $nara "Mika: $beforeJoin"
    Wait-Absent $mika 'Só neste nó'
    Click-Control $mika 'Usuários do grupo'
    $null = Wait-Control $mika 'Adicionar Nara'
    Click-Control $mika 'Usuários do grupo'
    Click-Control $mika 'Criar canal'
    Set-Field $mika 'Código do canal' 'midia'
    Click-Control $mika 'Confirmar canal'
    Click-Control $nara '# midia'
    Set-Field $mika 'Mensagem' 'Rascunho do canal'
    Click-Control $mika '# geral'
    $null = Wait-Control $mika '0/500'
    Click-Control $mika '# midia'
    $null = Wait-Control $mika '17/500'

    Click-Control $mika 'Entrar na chamada'
    $null = Wait-Control $nara '[M] Mika'
    Click-Control $nara 'Entrar na chamada'
    $null = Wait-Control $mika '[N] Nara'
    $null = Wait-Control $mika 'Chamada conectada · 1 pares'
    Click-Control $mika 'Sair da chamada'
    Wait-Absent $nara '[M] Mika'
    Click-Control $nara 'Sair da chamada'
    $null = Wait-Control $nara 'Entrar na chamada'
    Wait-Absent $mika '[N] Nara'

    Click-Control $mika 'Usuários do grupo'
    Click-Control $mika 'Adicionar Nara'
    Click-Control $nara 'Amizades do Lira'
    Click-Control $nara 'Aceitar Mika'
    Click-Control $nara 'Mika · Online'
    $null = Wait-Control $nara 'Perfil editado pela janela nativa'
    $null = Wait-Control $nara 'Avatar de Mika'
    Click-Control $mika 'Editar perfil'
    Select-AvatarFile $mika $avatarGif
    $null = Wait-Control $mika 'Avatar de Mika · GIF animado'
    Wait-Absent $nara 'Avatar de Mika · GIF animado'
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Salvar configurações'
    $null = Wait-Control $mika 'Avatar de Mika · GIF animado'
    $null = Wait-Control $nara 'Avatar de Mika · GIF animado'
    Click-Control $mika 'Amizades do Lira'
    Click-Control $mika 'Nara · Online'
    Set-Field $mika 'Mensagem' 'Mensagem privada nativa'
    Click-Control $mika 'Enviar mensagem'
    $null = Wait-Control $nara 'Mika: Mensagem privada nativa'
    if ($UseMouse) {
        Drop-ChatFiles $mika 'Mika: Mensagem privada nativa' @($binary)
    } else {
        Select-NativeFile $mika 'Enviar arquivo' 'Escolher arquivo do chat' $binary
    }
    $null = Wait-Control $mika 'Arquivo enviado'
    Test-ReceivedChatFile $binary (Join-Path $data 'dados recebidos.bin')

    Click-Control $mika 'Entrar na chamada privada'
    Click-Control $nara 'Entrar na chamada privada'
    $null = Wait-Control $mika 'Chamada conectada · 1 pares'
    $null = Wait-Control $nara 'Chamada conectada · 1 pares'
    $null = Wait-Control $nara 'Microfone de Mika silenciado'
    Click-Control $mika 'Ativar microfone'
    $null = Wait-Control $nara 'Voz de Mika recebida'
    Click-Control $mika 'Selecionar microfone'
    Click-Control $mika 'Padrão do sistema'
    Wait-Absent $mika 'Entrada de áudio'
    Click-Control $mika 'Selecionar microfone'
    $null = Wait-Control $mika 'Selecionado: Padrão do sistema'
    Click-Control $mika 'Selecionar microfone'
    $null = Wait-Control $nara 'Voz de Mika recebida'
    Click-Control $mika 'Silenciar microfone'
    $null = Wait-Control $nara 'Microfone de Mika silenciado'
    Wait-Absent $nara 'Voz de Mika recebida'
    Click-Control $nara 'Desativar áudio'
    $null = Wait-Control $nara 'Ativar áudio'
    Click-Control $nara 'Selecionar saída de áudio'
    Click-Control $nara 'Headset de teste'
    Wait-Absent $nara 'Saída de áudio'
    $null = Wait-Control $nara 'Ativar áudio'
    Click-Control $mika 'Compartilhar tela'
    Click-Control $mika 'Atualizar janelas'
    $null = Wait-Control $mika 'Tela 1'
    Click-Control $mika 'Janelas'
    Click-Control $mika 'Fonte nativa de teste'
    $null = Wait-Control $mika 'Prévia da fonte pronta'
    Wait-Absent $nara 'Tela de Mika'
    Click-Control $mika 'Compartilhar áudio da fonte'
    Click-Control $mika 'Iniciar compartilhamento'
    Assert-NativeCaptureStarted $mika
    Wait-Absent $mika 'Iniciar compartilhamento'
    Click-Control $mika 'Ampliar prévia da sua transmissão'
    $null = Wait-Control $mika 'Sua transmissão'
    Click-Control $mika 'Fechar prévia'
    Wait-Absent $mika 'Sua transmissão'
    $null = Wait-Control $nara 'Tela de Mika'
    $null = Wait-Control $nara 'Assistir à live'
    Wait-Absent $nara 'Tela cheia'
    Wait-Absent $nara 'Som da janela recebido'
    Click-Control $nara 'Assistir à live'
    $null = Wait-Control $nara 'Tela cheia'
    Click-Control $nara 'i'
    $null = Wait-Control $nara 'Estatísticas da transmissão'
    Assert-ReceivedVideoRates $nara
    Click-Control $nara 'i'
    Wait-Absent $nara 'Estatísticas da transmissão'
    $null = Wait-Control $nara 'Som da janela recebido'
    $null = Wait-Control $nara 'Microfone de Mika silenciado'
    Click-Control $nara 'Ativar áudio'
    $null = Wait-Control $nara 'Desativar áudio'
    Click-Control $nara 'Tela cheia'
    $null = Wait-Control $nara 'Sair da tela cheia'
    Click-Control $nara 'i'
    $null = Wait-Control $nara 'Estatísticas da transmissão'
    Click-Control $nara 'Sair da tela cheia'
    $null = Wait-Control $nara 'Tela cheia'
    Click-Control $nara 'Parar de assistir'
    $null = Wait-Control $nara 'Assistir à live'
    Wait-Absent $nara 'Estatísticas da transmissão'
    Wait-Absent $nara 'Som da janela recebido'
    Click-Control $nara 'Assistir à live'
    $null = Wait-Control $nara 'Som da janela recebido'
    Click-Control $nara 'i'
    $null = Wait-Control $nara 'Estatísticas da transmissão'
    Click-Control $mika 'Parar compartilhamento'
    Wait-Absent $mika 'Ampliar prévia da sua transmissão'
    Wait-Absent $nara 'Tela de Mika'
    Wait-Absent $nara 'Assistir à live'
    Wait-Absent $nara 'Estatísticas da transmissão'
    Wait-Absent $nara 'Som da janela recebido'

    $primary = [Windows.Forms.Screen]::PrimaryScreen
    $other = [Windows.Forms.Screen]::AllScreens | Where-Object { !$_.Primary } | Select-Object -Last 1
    if (!$other) { $other = $primary }
    $mikaLayout = Move-TestWindow $mika $other 42
    $naraLayout = Move-TestWindow $nara $primary 95
    @($mikaLayout, $naraLayout) | ConvertTo-Json -Depth 4 |
        Set-Content -LiteralPath (Join-Path $data 'window-layout-expected.json') -Encoding UTF8
    [NativeTestWindow]::Maximize((Find-Named $desktop $children $nara).Current.NativeWindowHandle, $true)
    Wait-WindowMaximized $nara $true
    Close-Prototype $app
    $closedDeadline = [DateTime]::UtcNow.AddSeconds(5)
    while (Find-Named $desktop $children $nara) {
        if ([DateTime]::UtcNow -ge $closedDeadline) { throw '[--muted] A segunda conta não encerrou antes da reabertura.' }
        Start-Sleep -Milliseconds 80
    }
    foreach ($name in 'Mika', 'Nara') {
        Copy-Item -LiteralPath (Join-Path $data "teste/$name/window.ron") -Destination (Join-Path $data "$name-window-before-reopen.ron")
    }
    Remove-Item -LiteralPath $avatarGif
    $app = Start-Process -FilePath $Executable -ArgumentList $appArguments -PassThru
    $null = Wait-Control $mika 'Avatar de Mika · GIF animado'
    $null = Wait-Control $nara 'Ainda sem mensagens'
    Assert-WindowLayout $mika $mikaLayout
    Wait-WindowMaximized $nara $true
    [NativeTestWindow]::Maximize((Find-Named $desktop $children $nara).Current.NativeWindowHandle, $false)
    Wait-WindowMaximized $nara $false
    Assert-WindowLayout $nara $naraLayout
    Click-Control $nara 'Amizades do Lira'
    Click-Control $nara 'Mika · Online'
    $null = Wait-Control $nara 'Avatar de Mika · GIF animado'
    $null = Wait-Control $nara 'Salvar dados de teste.bin'
    Click-Control $mika 'Editar perfil'
    Click-Control $mika 'Remover avatar'
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Avatar de Mika · GIF animado'
    Wait-Absent $nara 'Avatar de Mika · GIF animado'
    Write-Output '[--muted] Chat, anexos, links, perfil, avatar, dispositivos, grupos, canais, amizade, mensagem privada, chamadas, mídia P2P e posição das janelas passaram.'
} catch {
    $failure = $_
    $keepFailureArtifacts = $true
    try {
        $rows = @()
        foreach ($name in @($mika, $nara)) {
            $main = Find-Named $desktop $children $name
            if (!$main) { continue }
            $processCondition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ProcessIdProperty, $main.Current.ProcessId)
            foreach ($top in $desktop.FindAll($children, $processCondition)) {
                $rows += [pscustomobject]@{ Window=$top.Current.Name; Name=$top.Current.Name; Type=$top.Current.ControlType.ProgrammaticName; Enabled=$top.Current.IsEnabled; NativeEnabled=[NativeFilePicker]::WindowEnabled([IntPtr]$top.Current.NativeWindowHandle); Offscreen=$top.Current.IsOffscreen; Bounds=$top.Current.BoundingRectangle.ToString() }
                foreach ($element in $top.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition)) {
                    $rows += [pscustomobject]@{ Window=$top.Current.Name; Name=$element.Current.Name; Type=$element.Current.ControlType.ProgrammaticName; Enabled=$element.Current.IsEnabled; Offscreen=$element.Current.IsOffscreen; Bounds=$element.Current.BoundingRectangle.ToString() }
                }
            }
        }
        ConvertTo-Json -InputObject @($rows) -Depth 3 | Set-Content -LiteralPath (Join-Path $data 'ui-failure.json') -Encoding UTF8
    } catch { Write-Warning '[--muted] A árvore de acessibilidade mudou durante a coleta da falha.' }
    Write-Warning "[--muted] Evidências da falha preservadas em $data"
    throw $failure
} finally {
    Close-Prototype $app
    Close-Prototype $source
    if ($sharedInvite) { Restore-TestClipboard $previousClipboard -IfText @($sharedInvite) }
    if (!$keepFailureArtifacts -and (Test-Path -LiteralPath $data)) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        if ($resolved.StartsWith($testRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

