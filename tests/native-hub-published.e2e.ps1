param([string]$Executable)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSHOME 'Modules/Microsoft.PowerShell.Utility')
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) {
    $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe'
    if (!(Test-Path -LiteralPath $Executable)) { $Executable = Join-Path $root 'target\native-prototype\release\lira-native.exe' }
    if (!(Test-Path -LiteralPath $Executable)) { $Executable = Join-Path $root 'src\native-prototype\target\release\lira-native.exe' }
}
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')

$testRoot = Join-Path $root 'target'
$null = New-Item -ItemType Directory -Path $testRoot -Force
$data = Join-Path $testRoot ('hub-published-e2e-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $data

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

$hubOut = Join-Path $data 'hub.out'
$hubErr = Join-Path $data 'hub.err'
$hubScript = Join-Path $PSScriptRoot 'fixtures\native-lira-hub.mjs'
$hubProcess = $null
$app = $null
$mika = 'Lira Clean Nativo — Mika [--muted]'

try {
    $hubProcess = Start-Process -WindowStyle Hidden -FilePath 'node' `
        -ArgumentList @(('"{0}"' -f $hubScript)) -PassThru `
        -RedirectStandardOutput $hubOut -RedirectStandardError $hubErr

    $hubUrl = ''
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        if ($hubProcess.HasExited) {
            $err = Get-Content -Raw -LiteralPath $hubErr -ErrorAction SilentlyContinue
            throw "[--muted] O servidor mock do Hub encerrou antes de ficar pronto: $err"
        }
        $out = Get-Content -Raw -LiteralPath $hubOut -ErrorAction SilentlyContinue
        if ($out -match 'READY\s+(ws://\S+)') {
            $hubUrl = $Matches[1]
            break
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$hubUrl) {
        throw '[--muted] Timeout aguardando servidor mock do Hub.'
    }

    $profile = Join-Path $data 'mika'
    $app = Start-Process -FilePath $Executable -ArgumentList @(
        '--nome', 'Mika', '--dados', ('"{0}"' -f $profile),
        '--mute-audio', '--fixture-audio', '--no-discovery',
        '--fixture-lira-hub', $hubUrl
    ) -PassThru -RedirectStandardOutput (Join-Path $data 'mika.log') -RedirectStandardError (Join-Path $data 'mika.err')

    $null = Wait-Control $mika 'Ainda sem mensagens'
    Click-Control $mika 'Salas disponíveis'

    # Deve listar tanto a sala do relay WS quanto as duas salas publicadas no Servidor Lira.
    $null = Wait-Control $mika '3 salas ativas'
    $null = Wait-Control $mika 'Vila.Friends'
    $null = Wait-Control $mika 'Espaço #1'
    $null = Wait-Control $mika 'Servidor Lira'
    $null = Wait-Control $mika '0 online'
    $null = Wait-Control $mika 'Espaço Ativo'
    $null = Wait-Control $mika '2 online'

    # Filtra pela sala do Servidor Lira com 0 online e tenta entrar como o usuário faria:
    # a UI deve informar claramente que não há anfitrião ativo.
    Set-TestField $mika 'Buscar salas' 'Espaço #1'
    Wait-Absent $mika 'Vila.Friends'
    Click-Control $mika 'Entrar'
    $null = Wait-Control $mika 'Esta sala do Servidor Lira está sem anfitrião ativo (0 online). Abra a sala no Lira normal para iniciá-la ou aguarde alguém entrar.'

    # Abre Configurações -> Conta e confirma que o modal não expande infinitamente.
    Click-Control $mika 'Editar perfil'
    Click-Control $mika 'Conta'
    $showBtn1 = Wait-Control $mika 'Mostrar'
    $right1 = $showBtn1.Current.BoundingRectangle.Right
    Start-Sleep -Milliseconds 700
    $showBtn2 = Wait-Control $mika 'Mostrar'
    $right2 = $showBtn2.Current.BoundingRectangle.Right
    $winRect = (Find-Named $desktop $children $mika).Current.BoundingRectangle
    if ([Math]::Abs($right2 - $right1) -gt 4 -or $right2 -gt $winRect.Right) {
        throw "[--muted] Modal de Conta expandiu indevidamente: right1=$right1 right2=$right2 winRight=$($winRect.Right)"
    }

    Write-Output '[--muted] Hub de salas públicas e modal Conta validados.'
} catch {
    if (Test-Path -LiteralPath $hubErr) {
        $he = Get-Content -Raw -LiteralPath $hubErr -ErrorAction SilentlyContinue
        if ($he) { Write-Warning ("Hub err:`n" + $he) }
    }
    $me = Get-Content -Raw -LiteralPath (Join-Path $data 'mika.err') -ErrorAction SilentlyContinue
    if ($me) { Write-Warning ("App err:`n" + $me) }
    throw
} finally {
    Close-Prototype $app
    if ($hubProcess -and !$hubProcess.HasExited) {
        Stop-Process -Id $hubProcess.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $data -Recurse -Force -ErrorAction SilentlyContinue
}
