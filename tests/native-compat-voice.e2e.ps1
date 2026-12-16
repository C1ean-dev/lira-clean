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
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class CompatContextInput {
    [StructLayout(LayoutKind.Sequential)] private struct Point { public int X, Y; }
    [DllImport("user32.dll")] private static extern bool ScreenToClient(IntPtr window, ref Point point);
    [DllImport("user32.dll")] private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    public static void RightClick(IntPtr window, int x, int y) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            var point = new Point { X = x, Y = y };
            if (!ScreenToClient(window, ref point)) throw new InvalidOperationException("Target window unavailable");
            var position = new IntPtr((point.Y << 16) | (point.X & 0xffff));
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

$testRoot = Join-Path $root 'target'
$null = New-Item -ItemType Directory -Path $testRoot -Force
$data = Join-Path $testRoot ('compat-voice-e2e-' + [Guid]::NewGuid().ToString('N'))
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
    throw "[--muted] Campo '$Name' indisponível em '$Window'."
}

$hostOut = Join-Path $data 'host.out'
$hostErr = Join-Path $data 'host.err'
$hostEvents = Join-Path $data 'host-events.jsonl'
$hostScript = Join-Path $PSScriptRoot 'fixtures\native-lira-host.mjs'
$hostProcess = $null
$app = $null
$mika = 'Lira Clean Nativo — Mika [--muted]'

try {
    $hostProcess = Start-Process -WindowStyle Hidden -FilePath 'node' `
        -ArgumentList @(('"{0}"' -f $hostScript), ('"{0}"' -f $hostEvents)) -PassThru `
        -RedirectStandardOutput $hostOut -RedirectStandardError $hostErr

    $wsUrl = ''
    $invite = ''
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    do {
        if ($hostProcess.HasExited) {
            $err = Get-Content -Raw -LiteralPath $hostErr -ErrorAction SilentlyContinue
            throw "[--muted] O host Lira fake encerrou antes de ficar pronto: $err"
        }
        $out = Get-Content -Raw -LiteralPath $hostOut -ErrorAction SilentlyContinue
        if ($out -match 'READY\s+(ws://\S+)\s+(LIRA-ALL:\S+)') {
            $wsUrl = $Matches[1]
            $invite = $Matches[2]
            break
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$wsUrl -or !$invite) {
        throw '[--muted] Timeout aguardando host Lira fake (PeerJS/Chromium).'
    }

    $profile = Join-Path $data 'mika'
    $app = Start-Process -FilePath $Executable -ArgumentList @(
        '--nome', 'Mika', '--dados', ('"{0}"' -f $profile),
        '--mute-audio', '--fixture-audio', '--no-discovery',
        '--fixture-lira-signaling', $wsUrl
    ) -PassThru -RedirectStandardOutput (Join-Path $data 'mika.log') -RedirectStandardError (Join-Path $data 'mika.err')

    $null = Wait-Control $mika 'Ainda sem mensagens'
    Click-Control $mika 'Entrar com convite'
    Set-TestField $mika 'Link de convite' $invite
    Click-Control $mika 'Entrar'

    # Confirma que MAP_SYNC chunked (>50 KB via PeerJS BinaryPack) chegou,
    # listou zonas abertas e casas com nome real, e listou o participante abaixo da casa.
    $null = Wait-Control $mika 'Canais de voz' -TimeoutSeconds 25
    $null = Wait-Control $mika 'Corredor Geral' -TimeoutSeconds 15
    $null = Wait-Control $mika 'Nova Sala Privada' -TimeoutSeconds 15
    $null = Wait-Control $mika 'Casa da Vila' -TimeoutSeconds 15
    $null = Wait-Control $mika 'Host (host)' -TimeoutSeconds 15
    $null = Wait-Control $mika 'Casa da Vila · Estúdio' -TimeoutSeconds 15
    Wait-Absent $mika 'Cofre'

    # Deve abrir já com o chat de texto visível; como Host está na mesma casa,
    # a faixa da chamada aparece mostrando apenas quem está na mesma chamada,
    # o aviso lateral confirma E2EE + SFrame e o host Chromium valida a prova DTLS assinada.
    $null = Wait-Control $mika 'Mensagem' -TimeoutSeconds 10
    $null = Wait-Control $mika 'Na chamada · 2 pessoas' -TimeoutSeconds 10
    $null = Wait-Control $mika 'Chat e mídia cifrados de ponta a ponta (E2EE + SFrame).' -TimeoutSeconds 10

    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $mediaE2eeVerified = $false
    do {
        if (Test-Path -LiteralPath $hostEvents) {
            $events = @(Get-Content -LiteralPath $hostEvents -ErrorAction SilentlyContinue | ForEach-Object {
                if ($_.Trim()) { $_ | ConvertFrom-Json }
            })
            $hasOffer = $events | Where-Object { $_.event -eq 'MEDIA_OFFER' -and $_.e2eeMedia -eq $true }
            $hasDtls = $events | Where-Object { $_.event -eq 'E2EE_CALL_SIGNAL_VERIFIED' -and $_.signatureValid -eq $true -and $_.dtlsMatch -eq $true }
            if ($hasOffer -and $hasDtls) {
                $mediaE2eeVerified = $true
                break
            }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$mediaE2eeVerified) {
        $rawEvents = Get-Content -Raw -LiteralPath $hostEvents -ErrorAction SilentlyContinue
        throw "[--muted] O host PeerJS/WebCrypto não recebeu MEDIA_OFFER com e2eeMedia=true + E2EE_CALL_SIGNAL válido. Eventos: $rawEvents"
    }

    # Seleciona a zona vazia pela interface como o usuário faria:
    # ninguém mais está na mesma chamada, então os participantes saem da área
    # principal e fica apenas o chat de texto.
    Click-Control $mika 'Nova Sala Privada'
    Wait-Absent $mika 'Na chamada · 2 pessoas'
    $null = Wait-Control $mika 'Mensagem' -TimeoutSeconds 10

    # Confirma no host PeerJS real que recebeu PLAYER_UPDATE da zona selecionada
    # e confirma na UI a zona criada ao vivo via MAP_EDIT.
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $zoneUpdateReceived = $false
    do {
        if (Test-Path -LiteralPath $hostEvents) {
            $events = Get-Content -LiteralPath $hostEvents -ErrorAction SilentlyContinue | ForEach-Object {
                if ($_.Trim()) { $_ | ConvertFrom-Json }
            }
            if ($events | Where-Object { $_.event -eq 'PLAYER_UPDATE' -and $_.currentZoneId -eq 'zone-private' -and $null -eq $_.currentHouseId }) {
                $zoneUpdateReceived = $true
                break
            }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$zoneUpdateReceived) {
        $rawEvents = Get-Content -Raw -LiteralPath $hostEvents -ErrorAction SilentlyContinue
        throw "[--muted] O host PeerJS não recebeu PLAYER_UPDATE da zona 'zone-private'. Eventos: $rawEvents"
    }

    $null = Wait-Control $mika 'Sala Criada Ao Vivo' -TimeoutSeconds 15

    # Clica com botão direito no participante listado sob o canal de voz e verifica
    # controle de volume da voz + Teleportar + Adicionar amigo; clica em Teleportar.
    $hostRow = Wait-Control $mika 'Host (host)'
    $rootWin = Find-Named $desktop $children $mika
    $hwnd = [IntPtr]$rootWin.Current.NativeWindowHandle
    $rect = $hostRow.Current.BoundingRectangle
    [CompatContextInput]::RightClick($hwnd, [int]($rect.X + $rect.Width / 2), [int]($rect.Y + $rect.Height / 2))
    $null = Wait-Control $mika 'Silenciar voz'
    $null = Wait-Control $mika 'Teleportar'
    $null = Wait-Control $mika 'Adicionar amigo'
    Click-Control $mika 'Teleportar'
    $null = Wait-Control $mika 'Na chamada · 2 pessoas'

    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $teleportReceived = $false
    do {
        if (Test-Path -LiteralPath $hostEvents) {
            $events = @(Get-Content -LiteralPath $hostEvents -ErrorAction SilentlyContinue | ForEach-Object {
                if ($_.Trim()) { $_ | ConvertFrom-Json }
            })
            $zoneIdx = -1
            for ($i = 0; $i -lt $events.Count; $i++) {
                if ($events[$i].event -eq 'PLAYER_UPDATE' -and $events[$i].currentZoneId -eq 'zone-private') { $zoneIdx = $i }
                if ($zoneIdx -ge 0 -and $i -gt $zoneIdx -and $events[$i].event -eq 'PLAYER_UPDATE' -and $events[$i].currentZoneId -eq 'house-zone-furn-a' -and $events[$i].currentHouseId -eq 'furn-a') {
                    $teleportReceived = $true
                    break
                }
            }
            if ($teleportReceived) { break }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$teleportReceived) {
        $rawEvents = Get-Content -Raw -LiteralPath $hostEvents -ErrorAction SilentlyContinue
        throw "[--muted] O host PeerJS não recebeu PLAYER_UPDATE do teleporte para a casa do Host. Eventos: $rawEvents"
    }

    # Clica com botão direito em Host (host) e escolhe Adicionar amigo:
    # confirma no host Chromium que o pedido de amizade cifrado chegou via E2EE_DIRECT_ENVELOPE,
    # e confirma em Amigos do Lira o status Online · Na mesma sala e a DM recebida de volta.
    $hostRow = Wait-Control $mika 'Host (host)'
    $rect = $hostRow.Current.BoundingRectangle
    [CompatContextInput]::RightClick($hwnd, [int]($rect.X + $rect.Width / 2), [int]($rect.Y + $rect.Height / 2))
    Click-Control $mika 'Adicionar amigo'

    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $friendReqReceived = $false
    do {
        if (Test-Path -LiteralPath $hostEvents) {
            $events = @(Get-Content -LiteralPath $hostEvents -ErrorAction SilentlyContinue | ForEach-Object {
                if ($_.Trim()) { $_ | ConvertFrom-Json }
            })
            if ($events | Where-Object { $_.event -eq 'E2EE_DIRECT_DM' -and $_.hasFriendRequest -eq $true -and $_.friendRequestTo -eq 'u-hostfriend0000000001' }) {
                $friendReqReceived = $true
                break
            }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$friendReqReceived) {
        $rawEvents = Get-Content -Raw -LiteralPath $hostEvents -ErrorAction SilentlyContinue
        throw "[--muted] O host Chromium não recebeu/decifrou o pedido de amizade via E2EE_DIRECT_ENVELOPE. Eventos: $rawEvents"
    }

    Click-Control $mika 'Amigos do Lira'
    $null = Wait-Control $mika 'Online · Na mesma sala' -TimeoutSeconds 10
    $null = Wait-Control $mika 'Solicitação de amizade' -TimeoutSeconds 10
    $null = Wait-Control $mika 'oi do Host na sala' -TimeoutSeconds 10
    $mikaWindow = Find-Named $desktop $children $mika
    $badGlyph = $mikaWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
        ForEach-Object { $_.Current.Name } |
        Where-Object { $_ -and ($_.Contains([char]0x25CF) -or $_.Contains([char]::ConvertFromUtf32(0x1F91D))) } |
        Select-Object -First 1
    if ($badGlyph) {
        throw "[--muted] Glifo tofu encontrado em Amigos do Lira: $badGlyph"
    }

    Write-Output '[--muted] Canais de voz, volume por usuário, pedido de amizade + DM E2EE na sala, presença online e MAP_EDIT passaram.'
} catch {
    if (Test-Path -LiteralPath $hostEvents) {
        Write-Warning ("Host events:`n" + (Get-Content -Raw -LiteralPath $hostEvents -ErrorAction SilentlyContinue))
    }
    if (Test-Path -LiteralPath $hostErr) {
        $he = Get-Content -Raw -LiteralPath $hostErr -ErrorAction SilentlyContinue
        if ($he) { Write-Warning ("Host err:`n" + $he) }
    }
    $me = Get-Content -Raw -LiteralPath (Join-Path $data 'mika.err') -ErrorAction SilentlyContinue
    if ($me) { Write-Warning ("Mika err:`n" + $me) }
    $window = Find-Named $desktop $children $mika
    if ($window) {
        $texts = $window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
            ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique -First 40
        Write-Warning ("UI texts: " + ($texts -join ' | '))
    }
    throw
} finally {
    if ($app) { Close-Prototype $app }
    if ($hostProcess -and !$hostProcess.HasExited) {
        try { $hostProcess.Kill() } catch {}
        try { $hostProcess.WaitForExit(3000) | Out-Null } catch {}
    }
    Remove-Item -LiteralPath $data -Recurse -Force -ErrorAction SilentlyContinue
}
