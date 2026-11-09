param([string]$Executable)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) { $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ContextInput {
    [StructLayout(LayoutKind.Sequential)] private struct Point { public int X, Y; }
    [DllImport("user32.dll")] private static extern bool ScreenToClient(IntPtr window, ref Point point);
    [DllImport("user32.dll")] private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    // Target only the test window. Never move the cursor or inject global input.
    public static void RightClick(IntPtr window, int x, int y) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            var point = new Point { X = x, Y = y };
            if (!ScreenToClient(window, ref point)) throw new InvalidOperationException("Target window unavailable");
            var position = new IntPtr((point.Y << 16) | (point.X & 0xffff));
            // Refresh winit's pointer after WM_MOUSELEAVE, without OS input.
            if (!PostMessage(window, 0x200, IntPtr.Zero, new IntPtr((point.Y << 16) | ((point.X - 1) & 0xffff)))
                || !PostMessage(window, 0x200, IntPtr.Zero, position)
                || !PostMessage(window, 0x204, new IntPtr(2), position)
                || !PostMessage(window, 0x205, IntPtr.Zero, position)) {
                throw new InvalidOperationException("Context-menu input was not delivered");
            }
        } finally {
            if (previous != IntPtr.Zero) SetThreadDpiAwarenessContext(previous);
        }
    }
}
'@

$title = 'Lira Clean Nativo — Contexto [--muted]'
$data = Join-Path $root ('target\context-e2e-' + [Guid]::NewGuid().ToString('N'))
$app = $null
$keepFailureArtifacts = $false
$testClipboard = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($text in 'Olá, você', 'mensagem', 'https://example.com/teste', 'aguardando convite', 'Colado pelo fundo do chat', '#contexto', 'Contexto') {
    $null = $testClipboard.Add($text)
}
# Materialize clipboard formats while the original owner is alive.
$clipboard = [Windows.Forms.DataObject]::new()
$original = (Get-TestClipboardData)
if ($original) {
    foreach ($format in $original.GetFormats($false)) {
        try { $clipboard.SetData($format, $false, $original.GetData($format, $false)) } catch { }
    }
}

function Editor([string]$Name) {
    $condition = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name),
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit))
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    do {
        $window = Find-Named $desktop $children $title
        if ($window) {
            $element = $window.FindFirst($descendants, $condition)
            if ($element) { return $element }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Campo '$Name' ausente."
}
function Set-Field([string]$Name, [string]$Text) {
    $element = Editor $Name
    $value = $element.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
    $value.SetValue($Text)
    Assert-Text $Name $Text
}
function Assert-Text([string]$Name, [string]$Text) {
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $value = (Editor $Name).GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
        if ($value.Current.Value -ceq $Text) { return }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Texto inesperado no campo '$Name'. Esperava '$Text'; recebeu '$($value.Current.Value)'."
}
function Open-Context([string]$Name, [switch]$Field) {
    Write-Output "[--muted] Abrindo contexto: $Name."
    $script:contextTarget = [pscustomobject]@{ Name = $Name; Field = [bool]$Field }
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        $element = if ($Field) { Editor $Name } else { Wait-Control $title $Name }
        $window = Find-Named $desktop $children $title
        if (!$window) { Start-Sleep -Milliseconds 100; continue }
        $handle = [IntPtr]$window.Current.NativeWindowHandle
        $rect = $element.Current.BoundingRectangle
        [ContextInput]::RightClick($handle, [int]($rect.X + $rect.Width / 2), [int]($rect.Y + $rect.Height / 2))
        $deadline = [DateTime]::UtcNow.AddSeconds(1)
        do {
            if (Find-Named (Find-Named $desktop $children $title) $descendants 'Menu de contexto') { return }
            Start-Sleep -Milliseconds 80
        } while ([DateTime]::UtcNow -lt $deadline)
    }
    throw "[--muted] O menu de contexto de '$Name' não abriu após o clique direito."
}
function Menu-Click([string]$Name, [double]$TimeoutSeconds = 6) {
    Write-Output "[--muted] Menu > $Name"
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $missingSince = $null
    do {
        $window = Find-Named $desktop $children $title
        if (!$window) { Start-Sleep -Milliseconds 100; continue }
        if (!(Find-Named $window $descendants 'Menu de contexto')) {
            if (!$missingSince) { $missingSince = [DateTime]::UtcNow }
            if (([DateTime]::UtcNow - $missingSince).TotalMilliseconds -ge 300 -and $script:contextTarget) {
                Open-Context $script:contextTarget.Name -Field:$script:contextTarget.Field
                $missingSince = $null
            }
            Start-Sleep -Milliseconds 100
            continue
        }
        $missingSince = $null
        $items = $window.FindAll($descendants, [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name))
        for ($index = $items.Count - 1; $index -ge 0; $index--) {
            $item = $items.Item($index)
            $invoke = $null
            if ($item.Current.IsEnabled -and $item.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$invoke)) {
                $invoke.Invoke()
                Wait-Absent $title 'Menu de contexto'
                return
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Ação de contexto '$Name' indisponível."
}
function Start-App {
    $script:app = Start-Process -FilePath $Executable -ArgumentList @('--nome', 'Contexto', '--mute-audio', '--fixture-audio', '--dados', ('"{0}"' -f $data)) -PassThru -RedirectStandardError (Join-Path $data 'app.err')
    $null = Wait-Control $title 'Copiar convite'
}

try {
    $null = New-Item -ItemType Directory -Path $data
    Start-App
    Set-TestClipboardText 'Olá, você'
    Open-Context 'Mensagem' -Field
    $null = Wait-Control $title 'Colar'
    $null = Wait-Control $title 'Verificar ortografia'
    Menu-Click 'Colar'
    Assert-Text 'Mensagem' 'Olá, você'
    Open-Context 'Mensagem' -Field
    Menu-Click 'Selecionar tudo'
    Open-Context 'Mensagem' -Field
    Menu-Click 'Recortar'
    Assert-Text 'Mensagem' ''
    if ((Get-TestClipboardText) -cne 'Olá, você') { throw '[--muted] Recortar não copiou a seleção Unicode.' }
    Open-Context 'Mensagem' -Field
    Menu-Click 'Desfazer'
    Assert-Text 'Mensagem' 'Olá, você'
    Open-Context 'Mensagem' -Field
    Menu-Click 'Refazer'
    Assert-Text 'Mensagem' ''
    Set-Field 'Mensagem' 'menssagem'
    Open-Context 'Mensagem' -Field
    $null = Wait-Control $title 'Sugestões para “menssagem”'
    Menu-Click 'mensagem'
    Assert-Text 'Mensagem' 'mensagem'
    $null = Wait-Control $title 'Ainda sem mensagens'
    Click-Control $title 'Enviar mensagem'
    $null = Wait-Control $title 'Contexto: mensagem'
    Open-Context 'Contexto: mensagem'
    Menu-Click 'Copiar mensagem'
    if ((Get-TestClipboardText) -cne 'mensagem') { throw '[--muted] Copiar mensagem falhou.' }
    Set-Field 'Mensagem' 'https://example.com/teste'
    Click-Control $title 'Enviar mensagem'
    $null = Wait-Control $title 'https://example.com/teste'
    Open-Context 'https://example.com/teste'
    Menu-Click 'Copiar endereço do link'
    if ((Get-TestClipboardText) -cne 'https://example.com/teste') { throw '[--muted] Copiar endereço do link falhou.' }

    foreach ($name in 'Grupo de contexto', 'Outro grupo') {
        Click-Control $title 'Criar grupo'
        $null = Wait-Control $title 'Nome do grupo'
        Set-Field 'Nome do grupo' $name
        Click-Control $title 'Confirmar grupo'
        $null = Wait-Control $title $name
    }
    # Copy the clicked group's invite even while another group is selected.
    Open-Context 'Grupo de contexto'
    Menu-Click 'Copiar convite'
    $firstInvite = (Get-TestClipboardText)
    $null = $testClipboard.Add($firstInvite)
    if ($firstInvite -notmatch '^lira://join/v[123]/') { throw '[--muted] Convite inválido no menu do grupo.' }
    Open-Context 'Grupo de contexto'
    Menu-Click 'Abrir grupo'
    Set-TestClipboardText 'aguardando convite'
    Click-Control $title 'Copiar convite'
    Start-Sleep -Milliseconds 200
    if ((Get-TestClipboardText) -cne $firstInvite) { throw '[--muted] O menu copiou o convite de outro grupo.' }
    Open-Context 'Grupo de contexto'
    Menu-Click 'Criar canal'
    $null = Wait-Control $title 'Código do canal'
    Set-Field 'Código do canal' 'contexto'
    Click-Control $title 'Confirmar canal'
    $null = Wait-Control $title '# contexto'
    Set-TestClipboardText 'Colado pelo fundo do chat'
    Open-Context 'Dê um oi para começar a conversa.'
    Menu-Click 'Colar no campo de mensagem'
    Assert-Text 'Mensagem' 'Colado pelo fundo do chat'
    Open-Context '# contexto'
    Menu-Click 'Copiar nome do canal'
    if ((Get-TestClipboardText) -cne '#contexto') { throw '[--muted] Nome do canal incorreto no menu.' }
    Open-Context 'Grupo de contexto'
    Menu-Click 'Ver participantes'
    $null = Wait-Control $title 'Usuários'
    Open-Context 'Grupo de contexto'
    Menu-Click 'Sair do grupo'
    Click-Control $title 'Cancelar'
    $null = Wait-Control $title 'Grupo de contexto'
    Open-Context 'Grupo de contexto'
    Menu-Click 'Sair do grupo'
    Click-Control $title 'Confirmar saída do grupo'
    Wait-Absent $title 'Grupo de contexto'
    Close-Prototype $app
    Start-App
    Wait-Absent $title 'Grupo de contexto'
    $null = Wait-Control $title 'Outro grupo'
    Open-Context 'Contexto'
    Menu-Click 'Copiar meu nome'
    if ((Get-TestClipboardText) -cne 'Contexto') { throw '[--muted] Copiar nome do perfil falhou.' }
    Write-Output '[--muted] Menus por botão direito: colar, selecionar, recortar, desfazer/refazer, correção pt-BR e copiar mensagem passaram.'
    Write-Output '[--muted] Grupo clicado: convite correto, abrir, criar canal, participantes e saída persistida passaram. Sem mover o mouse.'
} catch {
    $failure = $_
    $keepFailureArtifacts = $true
    try {
        $window = Find-Named $desktop $children $title
        if ($window) {
            $dump = @($window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) | ForEach-Object {
                "UI: {0} [{1}] enabled={2}" -f $_.Current.Name, $_.Current.ControlType.ProgrammaticName, $_.Current.IsEnabled
            })
            $dump | Set-Content -LiteralPath (Join-Path $data 'ui.txt') -Encoding UTF8
            $dump | Write-Output
        }
    } catch { Write-Warning '[--muted] A árvore de acessibilidade mudou durante a coleta da falha.' }
    Write-Warning "[--muted] Evidências da falha preservadas em $data"
    throw $failure
} finally {
    Close-Prototype $app
    $savedClipboard = if ($clipboard.GetFormats($false).Count) { $clipboard } else { $null }
    Restore-TestClipboard $savedClipboard -IfText @($testClipboard)
    if (!$keepFailureArtifacts -and (Test-Path -LiteralPath $data)) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        $target = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path.TrimEnd('\') + '\'
        if ($resolved.StartsWith($target, [StringComparison]::OrdinalIgnoreCase)) { Remove-Item -LiteralPath $resolved -Recurse -Force }
    }
}
