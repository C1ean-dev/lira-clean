param([Parameter(Mandatory=$true)][string]$Executable)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type -AssemblyName System.Windows.Forms
$Executable = (Resolve-Path -LiteralPath $Executable).Path
$root = Split-Path -Parent $PSScriptRoot
$testRoot = Join-Path $root 'target'
$null = New-Item -ItemType Directory -Path $testRoot -Force
$data = Join-Path $testRoot ('room-host-e2e-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $data
$processes = @()
$previousClipboard = [Windows.Forms.Clipboard]::GetDataObject()
$lastInvite = ''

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
    throw "[--muted] Campo '$Name' indisponível em '$Window'."
}

function Start-RoomParticipant([string]$Name) {
    $profile = Join-Path $data $Name
    Start-Process -FilePath $Executable -ArgumentList @(
        '--nome', $Name, '--dados', ('"{0}"' -f $profile),
        '--mute-audio', '--fixture-audio', '--no-discovery',
        '--p2p-listen', '/ip4/127.0.0.1/udp/0/quic-v1'
    ) -PassThru -RedirectStandardOutput (Join-Path $data "$Name.log") -RedirectStandardError (Join-Path $data "$Name.err")
}

function Copy-RoomInvite([string]$Window) {
    $previous = [Windows.Forms.Clipboard]::GetText()
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $null = Click-Control $Window 'Copiar convite'
        $link = [Windows.Forms.Clipboard]::GetText()
        if ($link -match '^lira://join/v[23]/' -and $link -cne $previous) { return $link }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $deadline)
    throw '[--muted] O convite não incluiu o endereço do participante.'
}

function Join-Room([string]$Window, [string]$Invite) {
    Click-Control $Window 'Entrar com convite'
    Set-TestField $Window 'Link de convite' $Invite
    Click-Control $Window 'Confirmar grupo'
    Click-Control $Window 'Conexão P2P'
    $null = Wait-Control $Window 'Conectado diretamente'
}

function Send-TestChat([string]$Sender, [string]$Receiver, [string]$Name, [string]$Message) {
    Set-TestField $Sender 'Mensagem' $Message
    Click-Control $Sender 'Enviar mensagem'
    $null = Wait-Control $Receiver "${Name}: $Message"
}

$mika = 'Lira Clean Nativo — Mika [--muted]'
$nara = 'Lira Clean Nativo — Nara [--muted]'
$caio = 'Lira Clean Nativo — Caio [--muted]'
try {
    $creator = Start-RoomParticipant 'Mika'
    $processes += $creator
    $helper = Start-RoomParticipant 'Nara'
    $processes += $helper
    $null = Wait-Control $mika 'Ainda sem mensagens'
    $null = Wait-Control $nara 'Ainda sem mensagens'
    Click-Control $mika 'Criar grupo'
    Set-TestField $mika 'Nome do grupo' 'Sala sem servidor'
    Click-Control $mika 'Confirmar grupo'
    $null = Wait-Control $mika 'Sala sem servidor'
    $lastInvite = Copy-RoomInvite $mika
    Join-Room $nara $lastInvite
    Send-TestChat $mika $nara 'Mika' 'Conectamos pelo convite sem servidor'
    $lastInvite = Copy-RoomInvite $nara
    Close-Prototype $creator
    $guest = Start-RoomParticipant 'Caio'
    $processes += $guest
    $null = Wait-Control $caio 'Ainda sem mensagens'
    Join-Room $caio $lastInvite
    Send-TestChat $nara $caio 'Nara' 'A sala continua sem o criador'
    Click-Control $nara 'Entrar na chamada'
    Click-Control $caio 'Entrar na chamada'
    $null = Wait-Control $nara 'Chamada conectada · 1 pares'
    Click-Control $nara 'Ativar microfone'
    $null = Wait-Control $caio 'Voz de Nara recebida'
    Click-Control $nara 'Silenciar microfone'
    $null = Wait-Control $caio 'Microfone de Nara silenciado'
    # Restart the entry participant on new ephemeral TCP/QUIC ports. Existing
    # room members must recover using saved routes without another invitation.
    Close-Prototype $helper
    $helper = Start-RoomParticipant 'Nara'
    $processes += $helper
    $null = Wait-Control $nara 'Sala sem servidor'
    Click-Control $nara 'Sala sem servidor'
    Click-Control $nara 'Conexão P2P'
    $null = Wait-Control $nara 'Conectado diretamente'
    Send-TestChat $nara $caio 'Nara' 'Reconectamos depois de mudar as portas'
    $diagnostics = Get-Content -LiteralPath (Join-Path $data 'Caio\profile\logs\lira-native.jsonl') | ForEach-Object { $_ | ConvertFrom-Json }
    if (@($diagnostics | Where-Object event -EQ 'p2p-connected').Count -lt 2 -or !($diagnostics | Where-Object event -EQ 'p2p-disconnected')) {
        throw '[--muted] O diagnóstico não registrou a queda e a recuperação reais da conexão.'
    }
    Write-Output '[--muted] Reinício do participante com novas portas: reconexão sem outro convite, chat e diagnóstico da queda/recuperação passaram.'
    Write-Output '[--muted] Convite com rotas, chat sem bootstrap/mDNS, entrada por outro participante após a saída do criador e voz pela interface passaram.'
} finally {
    foreach ($testProcess in $processes) { Close-Prototype $testProcess }
    if ($lastInvite -and [Windows.Forms.Clipboard]::GetText() -ceq $lastInvite) {
        try {
            if ($previousClipboard) { [Windows.Forms.Clipboard]::SetDataObject($previousClipboard, $true, 10, 100) }
            else { [Windows.Forms.Clipboard]::Clear() }
        } catch { Write-Warning 'A área de transferência estava ocupada durante a restauração do teste.' }
    }
}
