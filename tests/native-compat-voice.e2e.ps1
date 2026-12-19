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
    [StructLayout(LayoutKind.Sequential)] private struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] private static extern bool ScreenToClient(IntPtr window, ref Point point);
    [DllImport("user32.dll")] private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wParam, string text);
    [DllImport("user32.dll", EntryPoint = "SendMessageW")] private static extern IntPtr SendInputMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] private static extern bool IsWindowEnabled(IntPtr window);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    public static bool ResizeTopLeft(IntPtr window, int width, int height) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            return SetWindowPos(window, IntPtr.Zero, 0, 0, width, height, 0x0414);
        } finally {
            if (previous != IntPtr.Zero) SetThreadDpiAwarenessContext(previous);
        }
    }
    public static int[] GetPhysicalSize(IntPtr window) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            Rect r;
            if (!GetWindowRect(window, out r)) return new[] { 0, 0 };
            return new[] { r.Right - r.Left, r.Bottom - r.Top };
        } finally {
            if (previous != IntPtr.Zero) SetThreadDpiAwarenessContext(previous);
        }
    }
    public static bool ParentReady(IntPtr parent, IntPtr dialog) {
        return parent != IntPtr.Zero && !IsWindowVisible(dialog) && IsWindowEnabled(parent);
    }
    public static bool SelectFile(IntPtr field, IntPtr open, string path) {
        if (SendMessage(field, 0x000C, IntPtr.Zero, path) == IntPtr.Zero) return false;
        SendInputMessage(field, 0x00B1, new IntPtr(-1), new IntPtr(-1));
        SendInputMessage(field, 0x0102, new IntPtr(' '), IntPtr.Zero);
        SendInputMessage(field, 0x0102, new IntPtr(8), IntPtr.Zero);
        System.Threading.Thread.Sleep(80);
        return PostMessage(open, 0x00F5, IntPtr.Zero, IntPtr.Zero);
    }
    public static void RightClickRatio(IntPtr window, double rx, double ry) {
        var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            Rect wr;
            if (!GetWindowRect(window, out wr)) throw new InvalidOperationException("Target window unavailable");
            var point = new Point {
                X = wr.Left + (int)Math.Round((wr.Right - wr.Left) * rx),
                Y = wr.Top + (int)Math.Round((wr.Bottom - wr.Top) * ry)
            };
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

function Select-CompatFile([string]$Window, [string]$Button, [string]$Title, [string]$Path, [double]$TimeoutSeconds = 12) {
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
        $dialog = Find-Named $desktop $children $Title
        if (!$dialog) {
            $dialog = Find-Named (Find-Named $desktop $children $Window) $descendants $Title
        }
        if ($dialog) {
            $dialogHandle = [IntPtr]$dialog.Current.NativeWindowHandle
            $field = $dialog.FindFirst($descendants, $fileName)
            $open = $dialog.FindFirst($descendants, $openButton)
            if ($field -and $open -and [CompatContextInput]::SelectFile(
                $field.Current.NativeWindowHandle, $open.Current.NativeWindowHandle, $Path
            )) {
                $closedDeadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
                do {
                    if ([CompatContextInput]::ParentReady($parentHandle, $dialogHandle)) { return }
                    Start-Sleep -Milliseconds 80
                } while ([DateTime]::UtcNow -lt $closedDeadline)
                throw "[--muted] O seletor '$Title' não fechou em '$Window'."
            }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] O seletor '$Title' não apresentou campo de arquivo e botão de confirmar."
}

function Wait-HostEvent([scriptblock]$Predicate, [string]$Description) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        if (Test-Path -LiteralPath $hostEvents) {
            $entries = @(Get-Content -LiteralPath $hostEvents -Encoding utf8 -ErrorAction SilentlyContinue | ForEach-Object {
                if ($_.Trim()) { $_ | ConvertFrom-Json }
            })
            $err = $entries | Where-Object { $_.event -in @('E2EE_GROUP_ERROR', 'HOST_CHAT_ERROR', 'MEDIA_ERROR') } | Select-Object -First 1
            if ($err) { throw "[--muted] Erro no host Chromium ($($err.event)): $($err.error)" }
            $hit = $entries | Where-Object $Predicate | Select-Object -First 1
            if ($hit) { return $hit }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Timeout aguardando evento do host: $Description."
}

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
$source = $null
$app = $null

function Wait-MediaEvent([string]$Name) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        foreach ($line in (Get-Content -LiteralPath $hostEvents -Encoding utf8)) {
            if ($line -notmatch '"event":"(TRACK|VOICE|VIDEO|SCREEN_AUDIO|SILENCE|HOST_DUMMY_VIDEO_SENT|HOST_LIVE_STATE|MEDIA_ERROR)"') { continue }
            $entry = $line | ConvertFrom-Json
            if ($entry.event -eq 'MEDIA_ERROR') { throw "[--muted] Host Chromium: $($entry.error)" }
            if ($entry.event -eq $Name) { return $entry }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Chromium não recebeu $Name."
}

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
    $null = Wait-Control $mika 'Canais de voz'
    $null = Wait-Control $mika 'Corredor Geral'
    $null = Wait-Control $mika 'Nova Sala Privada'
    $null = Wait-Control $mika 'Casa da Vila'
    $null = Wait-Control $mika 'Host (host)'
    $null = Wait-Control $mika 'Casa da Vila · Estúdio'
    Wait-Absent $mika 'Cofre'

    # A lista já recebeu a casa do anfitrião, mas Mika deve aparecer no corredor.
    $null = Wait-Control $mika 'Mensagem'
    Wait-Absent $mika 'Na chamada · 2 pessoas'
    $corridor = (Wait-Control $mika 'Corredor Geral').Current.BoundingRectangle
    $me = (Wait-Control $mika 'Mika (você)').Current.BoundingRectangle
    $next = (Wait-Control $mika 'Nova Sala Privada').Current.BoundingRectangle
    if ($me.Top -lt $corridor.Bottom -or $me.Bottom -gt $next.Top) {
        throw '[--muted] Mika deveria aparecer sob Corredor Geral.'
    }
    Click-Control $mika 'Casa da Vila'
    $null = Wait-Control $mika 'Na chamada · 2 pessoas'
    $null = Wait-Control $mika 'Chat e mídia cifrados de ponta a ponta (E2EE + SFrame).'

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

    $joinEv = Wait-HostEvent { $_.event -eq 'PLAYER_JOIN' } 'PLAYER_JOIN do Clean'
    if ($joinEv.liveOptIn -ne $true) {
        throw "[--muted] Clean deveria declarar liveOptIn=true no PLAYER_JOIN."
    }

    $track = Wait-MediaEvent 'TRACK'
    if ($track.kind -ne 'audio' -or $track.call -ne 'main') { throw '[--muted] Trilha inicial incorreta.' }

    # O host Lira envia trilha dummy de vídeo na chamada `main` mesmo sem live ativa:
    # a tela de live NÃO pode abrir enquanto `isScreenSharing` for falso.
    $null = Wait-MediaEvent 'HOST_DUMMY_VIDEO_SENT'
    Start-Sleep -Milliseconds 300
    $null = Wait-Control $mika 'Na chamada · 2 pessoas'
    Wait-Absent $mika 'Tela de Host'
    Wait-Absent $mika 'Silenciar live'
    Wait-Absent $mika 'Assistir à live'

    # Quando o host Lira inicia uma live real (`isScreenSharing: true`), o Clean NÃO
    # deve abrir a imagem automaticamente: só após o usuário clicar em "Assistir à live".
    $hostHttpBase = ($wsUrl -replace '^ws://', 'http://' -replace '/peerjs$', '')
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-live" -ContentType 'application/json' -Body '{"sharing":true}' | Out-Null
    $null = Wait-Control $mika 'Assistir à live'
    Start-Sleep -Milliseconds 500
    Wait-Absent $mika 'Tela de Host'
    Wait-Absent $mika 'Silenciar live'
    $prematureWatch = @(Get-Content -LiteralPath $hostEvents -Encoding utf8 -ErrorAction SilentlyContinue | ForEach-Object {
        if ($_.Trim()) { $_ | ConvertFrom-Json }
    }) | Where-Object { $_.event -eq 'LIVE_VIEW' -and $_.watch -eq $true }
    if ($prematureWatch.Count -gt 0) {
        throw '[--muted] Clean enviou LIVE_VIEW watch=true antes do clique em Assistir à live.'
    }

    # Ao clicar em "Assistir à live", Clean envia LIVE_VIEW watch=true e decodifica
    # Full HD (inclusive sem ffmpeg.exe instalado, via decoder OpenH264 embutido).
    Click-Control $mika 'Assistir à live'
    $null = Wait-HostEvent { $_.event -eq 'LIVE_VIEW' -and $_.watch -eq $true } 'LIVE_VIEW watch=true após clique'
    $null = Wait-Control $mika 'Tela de Host'
    $null = Wait-Control $mika 'Silenciar live'
    $null = Wait-Control $mika 'Parar de assistir'
    $null = Wait-Control $mika 'H.264 · 1920 × 1080 px'
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $hostRate = $null
    $lastRateText = $null
    do {
        $rootWindow = Find-Named $desktop $children $mika
        if ($rootWindow) {
            $allRateTexts = @($rootWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                ForEach-Object { $_.Current.Name } |
                Where-Object { $_ -match '^(\d+) FPS recebidos · (\d+) kbps · (\d+) FPS exibidos · (\d+) descartes locais$' })
            if ($allRateTexts.Count -gt 0) {
                $lastRateText = $allRateTexts[0]
            }
            $hostRate = $allRateTexts |
                Where-Object { $_ -match '^(\d+) FPS recebidos · (\d+) kbps · (\d+) FPS exibidos · (\d+) descartes locais$' -and [int]$Matches[1] -ge 30 -and [int]$Matches[3] -ge 25 } |
                Select-Object -First 1
        }
        if ($hostRate) { break }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$hostRate) { throw "[--muted] A live Full HD do Lira não alcançou a cadência esperada na UI. Última taxa vista: $lastRateText" }
    Write-Output "[--muted] Lira → Clean: $hostRate"
    # Confirme a resolução também em tela cheia, via controle da própria UI.
    Click-Control $mika 'Tela cheia'
    $null = Wait-Control $mika 'H.264 · 1920 × 1080 px'
    $null = Wait-Control $mika 'Sair da tela cheia'
    Click-Control $mika 'Sair da tela cheia'
    # Clicar em "Parar de assistir" fecha a live e envia LIVE_VIEW watch=false após o watch=true.
    $beforeStopLines = @(Get-Content -LiteralPath $hostEvents -Encoding utf8 -ErrorAction SilentlyContinue).Count
    Click-Control $mika 'Parar de assistir'
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    $stoppedWatch = $false
    do {
        $tail = @(Get-Content -LiteralPath $hostEvents -Encoding utf8 -ErrorAction SilentlyContinue | Select-Object -Skip $beforeStopLines | ForEach-Object {
            if ($_.Trim()) { $_ | ConvertFrom-Json }
        })
        if ($tail | Where-Object { $_.event -eq 'LIVE_VIEW' -and $_.watch -eq $false }) {
            $stoppedWatch = $true
            break
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$stoppedWatch) { throw '[--muted] Clean não enviou LIVE_VIEW watch=false após Parar de assistir.' }
    Wait-Absent $mika 'Tela de Host'
    Wait-Absent $mika 'Silenciar live'
    $null = Wait-Control $mika 'Assistir à live'
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-live" -ContentType 'application/json' -Body '{"sharing":false}' | Out-Null
    Wait-Absent $mika 'Assistir à live'
    Wait-Absent $mika 'Tela de Host'
    $null = Wait-Control $mika 'Na chamada · 2 pessoas'

    # Ao entrar na sala (Casa da Vila), o chat muda automaticamente para o canal da sala
    # e envia mensagens cifradas no escopo `zone:house-zone-furn-a`.
    $null = Wait-Control $mika '# Casa da Vila'
    Set-TestField $mika 'Mensagem' 'oi na sala da casa'
    Click-Control $mika 'Enviar mensagem'
    $zoneText = Wait-HostEvent { $_.event -eq 'GROUP_CHAT_RECEIVED' -and $_.content -eq 'oi na sala da casa' } 'mensagem de texto na sala'
    if ($zoneText.scope -ne 'zone:house-zone-furn-a' -or $zoneText.channelId -ne 'current-zone' -or $zoneText.zoneId -ne 'house-zone-furn-a') {
        throw "[--muted] Mensagem da sala saiu no escopo/canal errado: $($zoneText | ConvertTo-Json -Compress)"
    }

    # O host Lira envia um arquivo binário inline (.pdf) + imagem PNG sem texto na sala atual;
    # Mika recebe ambos na sala e consegue salvar o arquivo com conteúdo idêntico.
    $hostPdfBytes = [System.Text.Encoding]::UTF8.GetBytes("%PDF-1.7`nConteudo binario de prova " + ('X' * 4096))
    $hostPdfHash = ([System.Security.Cryptography.SHA256]::Create().ComputeHash($hostPdfBytes) | ForEach-Object { $_.ToString('x2') }) -join ''
    $hostPdfBody = @{
        zoneId = 'house-zone-furn-a'
        content = ''
        fileName = 'prova.pdf'
        mimeType = 'application/pdf'
        inlineBase64 = [Convert]::ToBase64String($hostPdfBytes)
    } | ConvertTo-Json -Compress
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-send-chat" -ContentType 'application/json' -Body $hostPdfBody | Out-Null
    $null = Wait-Control $mika 'Salvar prova.pdf'

    $savedPdf = Join-Path $data 'prova-salva.pdf'
    Select-CompatFile $mika 'Salvar prova.pdf' 'Salvar arquivo do chat' $savedPdf
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while (!(Test-Path -LiteralPath $savedPdf) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 100 }
    $savedPdfHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $savedPdf).Hash.ToLowerInvariant()
    if ($savedPdfHash -ne $hostPdfHash) {
        throw "[--muted] Hash do arquivo inline salvo divergiu: esperado $hostPdfHash, veio $savedPdfHash."
    }

    # O host Lira também envia um arquivo via `fileOffer` (P2P em pedaços de 128 KiB);
    # Mika baixa pela UI e confirma integridade byte a byte.
    $offerBytes = New-Object byte[] (300 * 1024)
    [System.Random]::new(42).NextBytes($offerBytes)
    $offerHash = ([System.Security.Cryptography.SHA256]::Create().ComputeHash($offerBytes) | ForEach-Object { $_.ToString('x2') }) -join ''
    $offerBody = @{
        zoneId = 'house-zone-furn-a'
        content = ''
        fileName = 'grande.bin'
        mimeType = 'application/octet-stream'
        offerBase64 = [Convert]::ToBase64String($offerBytes)
    } | ConvertTo-Json -Compress
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-send-chat" -ContentType 'application/json' -Body $offerBody | Out-Null
    $null = Wait-Control $mika 'Salvar grande.bin'
    $savedOffer = Join-Path $data 'grande-salvo.bin'
    Select-CompatFile $mika 'Salvar grande.bin' 'Salvar arquivo do chat' $savedOffer
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    while ((!(Test-Path -LiteralPath $savedOffer) -or (Get-Item -LiteralPath $savedOffer).Length -lt $offerBytes.Length) -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    $savedOfferHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $savedOffer).Hash.ToLowerInvariant()
    if ($savedOfferHash -ne $offerHash) {
        throw "[--muted] Hash do arquivo P2P (fileOffer) salvo divergiu: esperado $offerHash, veio $savedOfferHash."
    }

    # Mika envia um arquivo qualquer pela UI na sala atual e o host Chromium decifra
    # `encryptedAttachment` no escopo `zone:house-zone-furn-a` com SHA-256 idêntico.
    $uploadPath = Join-Path $data 'envio-qualquer.zip'
    $uploadBytes = New-Object byte[] 12345
    [System.Random]::new(99).NextBytes($uploadBytes)
    [IO.File]::WriteAllBytes($uploadPath, $uploadBytes)
    $uploadHash = ([System.Security.Cryptography.SHA256]::Create().ComputeHash($uploadBytes) | ForEach-Object { $_.ToString('x2') }) -join ''
    Select-CompatFile $mika 'Enviar arquivo' 'Escolher arquivo do chat' $uploadPath
    $uploaded = Wait-HostEvent { $_.event -eq 'GROUP_CHAT_RECEIVED' -and $_.attachmentName -eq 'envio-qualquer.zip' } 'anexo enviado pelo Clean'
    if ($uploaded.scope -ne 'zone:house-zone-furn-a' -or $uploaded.attachmentSha256 -ne $uploadHash -or $uploaded.attachmentSize -ne $uploadBytes.Length) {
        throw "[--muted] Anexo enviado pelo Clean divergiu no host: $($uploaded | ConvertTo-Json -Compress)"
    }

    Click-Control $mika 'Ativar microfone'
    $null = Wait-Control $mika 'Desativar microfone'
    $voice = Wait-MediaEvent 'VOICE'
    Write-Output "[--muted] Voz no Chromium após desmutar: $($voice.delayMs) ms, RMS $($voice.rms)."
    if ($voice.delayMs -gt 250 -or $voice.rms -lt 0.03) { throw '[--muted] Voz atrasada ou fraca no loopback.' }
    Click-Control $mika 'Desativar microfone'

    # Fonte em movimento Full HD, acima do teto antigo de 720p, sem transmitir a área de trabalho.
    $source = Start-Process -FilePath $Executable -ArgumentList '--fonte-teste', '--mute-audio' -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    $physSize = @(0, 0)
    do {
        Start-Sleep -Milliseconds 150
        $fixture = Find-Named $desktop $children 'Fonte nativa de teste'
        if (!$fixture -or $fixture.Current.ProcessId -ne $source.Id) { continue }
        $physSize = [CompatContextInput]::GetPhysicalSize([IntPtr]$fixture.Current.NativeWindowHandle)
        if ($physSize[0] -ge 1920 -and $physSize[1] -ge 1080) { break }
        $null = [CompatContextInput]::ResizeTopLeft([IntPtr]$fixture.Current.NativeWindowHandle, 1940, 1120)
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$fixture -or $fixture.Current.ProcessId -ne $source.Id -or $physSize[0] -lt 1920 -or $physSize[1] -lt 1080) {
        throw "[--muted] Não foi possível dimensionar a janela de teste (phys=$($physSize -join 'x'), exited=$($source.HasExited))."
    }
    Click-Control $mika 'Compartilhar tela'
    Click-Control $mika 'Janelas'
    Click-Control $mika 'Fonte nativa de teste'
    $null = Wait-Control $mika 'Prévia da fonte pronta'
    Click-Control $mika 'Compartilhar áudio da fonte'
    Click-Control $mika 'Iniciar compartilhamento'
    Wait-Absent $mika 'Iniciar compartilhamento'
    $null = Wait-Control $mika 'AO VIVO · tela'
    $thumbnailWidth = (Wait-Control $mika 'Ampliar prévia da sua transmissão').Current.BoundingRectangle.Width
    Click-Control $mika 'Ampliar prévia da sua transmissão'
    $null = Wait-Control $mika 'Sua transmissão'
    # A imagem no overlay deve preservar os pixels da janela capturada (sem
    # reaproveitar a miniatura de 640x360 nem a resolução de envio pela rede).
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    $preview = $null
    do {
        $rootWindow = Find-Named $desktop $children $mika
        if ($rootWindow) {
            $preview = $rootWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                Where-Object { $_.Current.Name -match '^Prévia local da transmissão · (\d+) × (\d+) px$' } |
                Select-Object -First 1
        }
        if ($preview) { break }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$preview -or !($preview.Current.Name -match '^Prévia local da transmissão · (\d+) × (\d+) px$')) {
        throw '[--muted] Imagem da transmissão ausente no overlay expandido.'
    }
    $previewWidth = [int]$Matches[1]
    $previewHeight = [int]$Matches[2]
    Write-Output "[--muted] Prévia local expandida: ${previewWidth}x${previewHeight}."
    if ($previewWidth -lt 900 -or $previewHeight -lt 530) {
        throw '[--muted] Overlay expandido perdeu detalhes da janela de teste.'
    }
    if ($preview.Current.BoundingRectangle.Width -le $thumbnailWidth * 1.5) {
        throw '[--muted] A imagem detalhada não ocupa o overlay expandido.'
    }
    Click-Control $mika 'Fechar prévia'
    Wait-Absent $mika 'Sua transmissão'
    $null = Wait-Control $mika 'Ampliar prévia da sua transmissão'
    # Enquanto o host (liveOptIn=true) não clicar para assistir (LIVE_VIEW watch=true),
    # o Clean NÃO pode enviar vídeo nem áudio da live.
    Start-Sleep -Milliseconds 1200
    $unwatched = @(Get-Content -LiteralPath $hostEvents -Encoding utf8 -ErrorAction SilentlyContinue | ForEach-Object {
        if ($_.Trim()) { $_ | ConvertFrom-Json }
    }) | Where-Object { $_.event -in @('UNWATCHED_VIDEO_FRAME', 'VIDEO', 'SCREEN_AUDIO') }
    if ($unwatched.Count -gt 0) {
        throw "[--muted] Clean enviou mídia de live antes de o host clicar para assistir: $($unwatched | ConvertTo-Json -Compress)"
    }
    # Host clica para assistir (LIVE_VIEW watch=true): vídeo Full HD fluido e áudio começam imediatamente.
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-watch-guest" -ContentType 'application/json' -Body '{"watch":true,"h":1080}' | Out-Null
    $video = Wait-MediaEvent 'VIDEO'
    Write-Output "[--muted] Vídeo decodificado no Chromium: $($video.width)x$($video.height)."
    if ($video.width -lt 1800 -or $video.height -lt 1000) { throw '[--muted] O Lira recebeu resolução inferior ao perfil Full HD.' }
    $rate = Wait-HostEvent { $_.event -eq 'VIDEO_RATE' -and $_.fps -ge 20 -and $_.width -ge 1800 -and $_.height -ge 1000 } 'live Full HD fluida recebida no Chromium'
    Write-Output "[--muted] Live recebida: $($rate.width)x$($rate.height), $($rate.fps) FPS, $($rate.kbps) kbps."
    $liveSound = Wait-MediaEvent 'SCREEN_AUDIO'
    Write-Output "[--muted] Áudio da janela com microfone desligado: RMS $($liveSound.rms)."
    # Host clica para parar de assistir (LIVE_VIEW watch=false): áudio da live volta a silêncio.
    Invoke-RestMethod -Method Post -Uri "$hostHttpBase/host-watch-guest" -ContentType 'application/json' -Body '{"watch":false,"h":0}' | Out-Null
    $null = Wait-MediaEvent 'SILENCE'
    Click-Control $mika 'Parar compartilhamento'
    Wait-Absent $mika 'AO VIVO · tela'
    Wait-Absent $mika 'Ampliar prévia da sua transmissão'

    # Seleciona a zona vazia pela interface como o usuário faria:
    # ninguém mais está na mesma chamada, então os participantes saem da área
    # principal e fica apenas o chat de texto.
    Click-Control $mika 'Nova Sala Privada'
    Wait-Absent $mika 'Na chamada · 2 pessoas'
    $null = Wait-Control $mika 'Mensagem'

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

    $null = Wait-Control $mika 'Sala Criada Ao Vivo'

    # Clica com botão direito no participante listado sob o canal de voz e verifica
    # controle de volume da voz + Teleportar + Adicionar amigo; clica em Teleportar.
    $hostRow = Wait-Control $mika 'Host (host)'
    $rootWin = Find-Named $desktop $children $mika
    $hwnd = [IntPtr]$rootWin.Current.NativeWindowHandle
    $winRect = $rootWin.Current.BoundingRectangle
    $rect = $hostRow.Current.BoundingRectangle
    [CompatContextInput]::RightClickRatio(
        $hwnd,
        ($rect.X + $rect.Width / 2 - $winRect.X) / $winRect.Width,
        ($rect.Y + $rect.Height / 2 - $winRect.Y) / $winRect.Height
    )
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
    $winRect = $rootWin.Current.BoundingRectangle
    $rect = $hostRow.Current.BoundingRectangle
    [CompatContextInput]::RightClickRatio(
        $hwnd,
        ($rect.X + $rect.Width / 2 - $winRect.X) / $winRect.Width,
        ($rect.Y + $rect.Height / 2 - $winRect.Y) / $winRect.Height
    )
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
    $null = Wait-Control $mika 'Online · Na mesma sala'
    $null = Wait-Control $mika 'Solicitação de amizade'
    $null = Wait-Control $mika 'oi do Host na sala'
    $mikaWindow = Find-Named $desktop $children $mika
    $badGlyph = $mikaWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
        ForEach-Object { $_.Current.Name } |
        Where-Object { $_ -and ($_.Contains([char]0x25CF) -or $_.Contains([char]::ConvertFromUtf32(0x1F91D))) } |
        Select-Object -First 1
    if ($badGlyph) {
        throw "[--muted] Glifo tofu encontrado em Amigos do Lira: $badGlyph"
    }

    Click-Control $mika 'Fechar conversa'
    Wait-Absent $mika 'Fechar conversa'
    Wait-Absent $mika 'Escolha um amigo na lista ou adicione alguém pelo código u-…'
    $send = (Wait-Control $mika 'Enviar pedido').Current.BoundingRectangle
    $copy = (Wait-Control $mika 'Copiar').Current.BoundingRectangle
    if ([Math]::Abs($send.Right - $copy.Right) -gt 80) {
        throw '[--muted] A lista de amigos não ocupou a largura disponível.'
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
            ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique -First 80
        Write-Warning ("UI texts: " + ($texts -join ' | '))
    }
    throw
} finally {
    if ($source) { Close-Prototype $source }
    if ($app) { Close-Prototype $app }
    if ($hostProcess -and !$hostProcess.HasExited) {
        if ($wsUrl -match '^ws://127.0.0.1:(\d+)/') {
            try {
                $null = Invoke-RestMethod -Method Post -Uri "http://127.0.0.1:$($Matches[1])/shutdown"
                $null = $hostProcess.WaitForExit(3000)
            } catch {}
        }
        if (!$hostProcess.HasExited) { try { $hostProcess.Kill() } catch {} }
        try { $hostProcess.WaitForExit(3000) | Out-Null } catch {}
    }
    Remove-Item -LiteralPath $data -Recurse -Force -ErrorAction SilentlyContinue
}
