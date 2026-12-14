param([string]$Executable)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) { $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')
$title = 'Lira Clean Nativo — Atualizacao [--muted]'
$data = Join-Path $root ('target\updates-e2e-' + [Guid]::NewGuid().ToString('N'))
$app = $null
$server = $null
try {
    $null = New-Item -ItemType Directory -Path $data
    $fixture = Join-Path $PSScriptRoot 'fixtures\native-update-server.cjs'
    $server = Start-Process -FilePath (Get-Command node.exe).Source -ArgumentList @(('"{0}"' -f $fixture), ('"{0}"' -f $data)) -WindowStyle Hidden -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while (!(Test-Path -LiteralPath (Join-Path $data 'endpoint.txt'))) {
        if ([DateTime]::UtcNow -gt $deadline) { throw '[--muted] O servidor de atualizações de teste não iniciou.' }
        Start-Sleep -Milliseconds 100
    }
    $endpoint = Get-Content -LiteralPath (Join-Path $data 'endpoint.txt') -Raw
    foreach ($scenario in 'github', 'manual', 'current', 'older', 'preview', 'offline', 'bad-hash', 'retry', 'new') {
        $profile = Join-Path $data $scenario
        $app = Start-Process -FilePath $Executable -ArgumentList @('--nome', 'Atualizacao', '--mute-audio', '--fixture-audio', '--fixture-update-url', ($endpoint + '?case=' + $scenario), '--dados', ('"{0}"' -f $profile)) -PassThru -RedirectStandardError (Join-Path $root ('target\native-updates-app-' + $scenario + '.err.log'))
        $null = Wait-Control $title 'Ainda sem mensagens'
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        while (!(Test-Path -LiteralPath (Join-Path $data ('checked-' + $scenario)))) {
            if ([DateTime]::UtcNow -gt $deadline) { throw '[--muted] O aplicativo não consultou as releases.' }
            Start-Sleep -Milliseconds 100
        }
        if ($scenario -in 'current', 'older', 'preview', 'offline') {
            Start-Sleep -Milliseconds 500
            $window = Find-Named $desktop $children $title
            $buttons = $window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                Where-Object { $_.Current.Name.StartsWith('Atualizar para ') }
            if ($buttons) { throw "[--muted] O botão apareceu sem uma nova release válida: $scenario." }
        } else {
            if ($scenario -eq 'manual') {
                Click-Control $title 'Editar perfil'
                $null = Wait-Control $title 'O Lira Clean está atualizado.'
                Click-Control $title 'Verificar atualizações'
                $null = Wait-Control $title 'Atualizar para 999.0.0'
                Click-Control $title 'Salvar configurações'
                Wait-Absent $title 'Salvar configurações'
            }
            Click-Control $title 'Atualizar para 999.0.0'
            if ($scenario -eq 'bad-hash') {
                $null = Wait-Control $title 'A verificação da atualização falhou. O instalador não será executado.'
                Wait-Absent $title 'Instalar atualização'
            } else {
                $null = Wait-Control $title 'Atualização baixada e verificada.'
                $installer = Join-Path $profile 'profile\updates\Lira-Clean-Nativo-999.0.0.exe'
                if ((Get-FileHash -LiteralPath $installer).Hash -cne (Get-FileHash -LiteralPath (Join-Path $data 'installer.bin')).Hash) { throw '[--muted] O instalador baixado difere da release.' }
                Click-Control $title 'Instalar atualização'
                $null = Wait-Control $title 'Instalador de teste iniciado.'
                $marker = [IO.File]::ReadAllText((Join-Path $profile 'profile\update-installer-test.json')) | ConvertFrom-Json
                if ($marker.version -cne '999.0.0' -or !$marker.wait_pid) { throw '[--muted] O instalador não recebeu a versão e o processo a aguardar.' }
            }
        }
        Close-Prototype $app
    }
    Write-Output '[--muted] Atualizações: botão oculto sem release nova, rejeição de previews e falhas de rede, hash conferido e instalação acionada pela interface passaram.'
    Write-Output '[--muted] Sem executar instalador real, reproduzir áudio ou mover o mouse.'
} finally {
    Close-Prototype $app
    if ($server -and !$server.HasExited) { $server.Kill(); $server.WaitForExit() }
    if (Test-Path -LiteralPath $data) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        $target = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path.TrimEnd('\') + '\'
        if ($resolved.StartsWith($target, [StringComparison]::OrdinalIgnoreCase)) { Remove-Item -LiteralPath $resolved -Recurse -Force }
    }
}
