param([string]$Executable, [switch]$UseMouse)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) { $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')
$title = 'Lira Clean Nativo — Relatorios [--muted]'
$data = Join-Path $root ('target\reports-e2e-' + [Guid]::NewGuid().ToString('N'))
$app = $null
$server = $null
$keepFailureArtifacts = $false

if ($UseMouse) {
    # Reuse the native suite's WinForms/OLE drag helper. Read its literal C#
    # here-string through the PowerShell AST; do not execute the other suite.
    $parseTokens = $null
    $parseErrors = $null
    $suite = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'native-lira.e2e.ps1'), [ref]$parseTokens, [ref]$parseErrors)
    $helper = $suite.Find({ param($node) $node -is [Management.Automation.Language.StringConstantExpressionAst] -and $node.Value.Contains('public static class NativeTestWindow') }, $true)
    if (!$helper) { throw '[--muted] O helper OLE da suíte nativa não foi encontrado.' }
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -ReferencedAssemblies 'System.Windows.Forms.dll', 'System.Drawing.dll' -TypeDefinition $helper.Value
}

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ReportSaveDialog {
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr param, string text);
    [DllImport("user32.dll", EntryPoint="SendMessageW")] private static extern IntPtr InputMessage(IntPtr window, uint message, IntPtr param, IntPtr data);
    [DllImport("user32.dll")] private static extern bool PostMessage(IntPtr window, uint message, IntPtr param, IntPtr data);
    public static bool Save(IntPtr field, IntPtr button, string path) {
        if (SendMessage(field, 0x000c, IntPtr.Zero, path) == IntPtr.Zero) return false;
        InputMessage(field, 0x00b1, new IntPtr(-1), new IntPtr(-1));
        InputMessage(field, 0x0102, new IntPtr(' '), IntPtr.Zero);
        InputMessage(field, 0x0102, new IntPtr(8), IntPtr.Zero);
        return PostMessage(button, 0x00f5, IntPtr.Zero, IntPtr.Zero);
    }
}
'@

function Test-ReportElementUnavailable($Failure) {
    $exception = $Failure.Exception
    while ($exception) {
        if ($exception -is [Windows.Automation.ElementNotAvailableException]) { return $true }
        $exception = $exception.InnerException
    }
    return $false
}
function Wait-ReportPattern([string]$Name, $Pattern, [switch]$Edit, [switch]$Last, [double]$TimeoutSeconds = 8) {
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
    if ($Edit) {
        $condition = [Windows.Automation.AndCondition]::new($condition,
            [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit))
    }
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    do {
        try {
            $window = Find-Named $desktop $children $title
            # UIA can temporarily omit or replace the root during an AccessKit
            # update. Reacquire it instead of dereferencing a missing snapshot.
            if ($window) {
                $element = $null
                if ($Last) {
                    $elements = $window.FindAll($descendants, $condition)
                    if ($elements.Count -gt 0) { $element = $elements.Item($elements.Count - 1) }
                } else {
                    $element = $window.FindFirst($descendants, $condition)
                }
                if ($element) {
                    $enabled = $element.Current.IsEnabled
                    if (!$Edit -or $enabled) {
                        # Disabled buttons may not expose InvokePattern. Their
                        # state is still needed by the duplicate-submit check.
                        $availablePattern = if ($enabled) { $element.GetCurrentPattern($Pattern) } else { $null }
                        return [pscustomobject]@{ Pattern = $availablePattern; Enabled = $enabled }
                    }
                }
            }
        } catch {
            if (!(Test-ReportElementUnavailable $_)) { throw }
            # The provider invalidated this element between lookup and access.
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] Controle '$Name' ausente em '$title' após aguardar a interface."
}
function Field([string]$Name) {
    (Wait-ReportPattern $Name ([Windows.Automation.ValuePattern]::Pattern) -Edit).Pattern
}
function Set-Field([string]$Name, [string]$Text) {
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    $written = $false
    do {
        try {
            $field = Field $Name
            if (!$written) { $field.SetValue($Text); $written = $true }
            if ($field.Current.Value -ceq $Text) { return }
        } catch {
            if (!(Test-ReportElementUnavailable $_)) { throw }
            $written = $false
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] '$Name' não recebeu o texto pela interface."
}
function Assert-Requests([int]$Expected) {
    if (@(Get-ChildItem -LiteralPath $data -Filter 'request-*.json').Count -ne $Expected) {
        throw "[--muted] Esperava $Expected envios; houve uma requisição ausente ou duplicada."
    }
}
function Send-Logs {
    $send = Wait-ReportPattern 'Enviar logs' ([Windows.Automation.InvokePattern]::Pattern) -Last
    if (!$send.Enabled) { throw '[--muted] Enviar logs está desabilitado.' }
    # Invoke once: retrying an ambiguous click could submit duplicate reports.
    $send.Pattern.Invoke()
}
function Select-ReportFile([string]$Button, [string]$DialogTitle, [string]$Path) {
    Click-Control $title $Button
    $automation = [Windows.Automation.AutomationElement]::AutomationIdProperty
    $class = [Windows.Automation.AutomationElement]::ClassNameProperty
    $filename = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.OrCondition]::new(
            [Windows.Automation.PropertyCondition]::new($automation, '1148'),
            [Windows.Automation.PropertyCondition]::new($automation, '1001')),
        [Windows.Automation.PropertyCondition]::new($class, 'Edit'))
    $confirmCondition = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.PropertyCondition]::new($automation, '1'),
        [Windows.Automation.PropertyCondition]::new($class, 'Button'))
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    do {
        $dialog = Find-Named $desktop $children $DialogTitle
        if (!$dialog) { $dialog = Find-Named (Find-Named $desktop $children $title) $descendants $DialogTitle }
        if ($dialog) {
            $edit = $dialog.FindFirst($descendants, $filename)
            $save = $dialog.FindFirst($descendants, $confirmCondition)
            if ($edit -and $save -and [ReportSaveDialog]::Save([IntPtr]$edit.Current.NativeWindowHandle, [IntPtr]$save.Current.NativeWindowHandle, $Path)) { return }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] O diálogo '$DialogTitle' não apresentou os controles de arquivo."
}

try {
    $null = New-Item -ItemType Directory -Path $data
    $node = (Get-Command node.exe).Source
    $fixture = Join-Path $PSScriptRoot 'fixtures\native-report-server.cjs'
    $server = Start-Process -FilePath $node -ArgumentList @(('"{0}"' -f $fixture), ('"{0}"' -f $data)) -WindowStyle Hidden -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        if (Test-Path -LiteralPath (Join-Path $data 'endpoint.txt')) { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    $endpoint = Get-Content -LiteralPath (Join-Path $data 'endpoint.txt') -Raw
    $app = Start-Process -FilePath $Executable -ArgumentList @('--nome', 'Relatorios', '--mute-audio', '--fixture-audio', '--fixture-report-url', $endpoint, '--dados', ('"{0}"' -f $data)) -PassThru -RedirectStandardError (Join-Path $data 'app.err.log')
    $null = Wait-Control $title 'Ainda sem mensagens'
    Set-Field 'Mensagem' 'CONVERSA_PRIVADA_NAO_DEVE_SER_COLETADA'
    Click-Control $title 'Enviar mensagem'
    $null = Wait-Control $title 'Relatorios: CONVERSA_PRIVADA_NAO_DEVE_SER_COLETADA'
    Click-Control $title 'Entrar com convite'
    $null = Wait-Control $title 'Link de convite'
    Set-Field 'Link de convite' 'lira://join/v1/SEGREDO_INVALIDO_NAO_ENVIAR'
    Click-Control $title 'Confirmar grupo'
    $null = Wait-Control $title 'Convite de internet inválido.'
    Click-Control $title 'Close window'
    Click-Control $title 'Enviar logs'
    $null = Wait-Control $title 'Enviar logs do Nativo'
    Wait-Absent $title 'Revisar logs'
    Wait-Absent $title 'Enviar relatório'
    Send-Logs
    $null = Wait-Control $title 'Informe um título entre 3 e 200 caracteres.'
    Assert-Requests 0
    Set-Field 'Título do problema' 'Falha de conexão no Nativo'
    Set-Field 'Descrição do problema' 'A conexão falhou ao abrir o grupo; estou enviando os eventos técnicos.'
    $attachment = Join-Path $data 'evidencia.bin'
    $bytes = [byte[]]::new(700000)
    [Random]::new(42).NextBytes($bytes)
    [IO.File]::WriteAllBytes($attachment, $bytes)
    if ($UseMouse) {
        $target = (Wait-Control $title 'Enviar logs do Nativo').Current.BoundingRectangle
        $window = Find-Named $desktop $children $title
        [NativeTestWindow]::DragFiles([IntPtr]$window.Current.NativeWindowHandle, [int]($target.X + $target.Width / 2), [int]($target.Y + $target.Height / 2), @($attachment))
    } else {
        Select-ReportFile 'Anexar arquivos' 'Anexar arquivos ao relatório' $attachment
    }
    $null = Wait-Control $title 'evidencia.bin (700000 bytes)'
    Click-Control $title 'Remover anexo evidencia.bin'
    Wait-Absent $title 'evidencia.bin (700000 bytes)'
    $oversized = Join-Path $data 'grande-demais.bin'
    $large = [IO.File]::Create($oversized)
    try { $large.SetLength(2097153) } finally { $large.Dispose() }
    Select-ReportFile 'Anexar arquivos' 'Anexar arquivos ao relatório' $oversized
    $null = Wait-Control $title 'grande-demais.bin: escolha um arquivo de até 2 MiB.'
    Select-ReportFile 'Anexar arquivos' 'Anexar arquivos ao relatório' $attachment
    $null = Wait-Control $title 'evidencia.bin (700000 bytes)'
    Add-Type -AssemblyName System.Drawing
    $image = Join-Path $data 'image.png'
    $bitmap = [Drawing.Bitmap]::new(2, 2)
    try { $bitmap.SetPixel(0, 0, [Drawing.Color]::Teal); $bitmap.Save($image, [Drawing.Imaging.ImageFormat]::Png) }
    finally { $bitmap.Dispose() }
    Select-ReportFile 'Anexar arquivos' 'Anexar arquivos ao relatório' $image
    $null = Wait-Control $title ('image.png (' + (Get-Item -LiteralPath $image).Length + ' bytes)')
    Assert-Requests 0
    Send-Logs
    $null = Wait-Control $title 'Enviando logs…'
    $sending = Wait-ReportPattern 'Enviar logs' ([Windows.Automation.InvokePattern]::Pattern) -Last
    if ($sending.Enabled) { throw '[--muted] Envio duplicado habilitado enquanto aguardava o serviço.' }
    $null = Wait-Control $title 'O serviço de relatórios respondeu HTTP 503. Tente novamente ou salve o relatório.'
    $null = Wait-Control $title 'Concluir pelo GitHub'
    Assert-Requests 1
    $request = [IO.File]::ReadAllText((Join-Path $data 'request-1.json'))
    $payload = $request | ConvertFrom-Json
    if ($payload.title -cne '[Nativo] Falha de conexão no Nativo' -or $payload.systemInfo.application -cne 'Lira Clean Nativo' -or $payload.rawFiles.Count -le 3) {
        throw '[--muted] O serviço não recebeu título, informações do Nativo e logs no formato esperado.'
    }
    if ($request.Contains('CONVERSA_PRIVADA_NAO_DEVE_SER_COLETADA') -or $request.Contains('SEGREDO_INVALIDO_NAO_ENVIAR') -or $request.Contains('lira://') -or $request.Contains('internet/') -or $request.Contains($data.Replace('\', '\\'))) {
        throw '[--muted] O relatório incluiu conteúdo privado ou localização do perfil.'
    }
    if (!$request.Contains('startup') -or !$request.Contains('connection-media-state')) { throw '[--muted] O relatório não incluiu os eventos técnicos reais.' }
    $p2p = $payload.rawFiles | Where-Object name -EQ 'p2p-conectividade.jsonl'
    if (!$p2p -or !$p2p.content.Contains('p2p-started') -or !$p2p.content.Contains('p2p-listener') -or !$p2p.content.Contains('p2p-discovery')) {
        throw '[--muted] O relatório enviado não contém o diagnóstico real da rede P2P.'
    }
    if (!$request.Contains('application-error') -or !$request.Contains('Convite de internet inválido.')) { throw '[--muted] O relatório não incluiu o erro reproduzido na interface.' }
    if ($payload.body -or !$payload.logSummaries) { throw '[--muted] O formato da requisição impediria o serviço de anexar o link do Gist na issue.' }
    $export = Join-Path $data 'relatorio-salvo.json'
    Select-ReportFile 'Salvar relatório' 'Salvar relatório do Lira Nativo' $export
    $null = Wait-Control $title 'Relatório salvo.'
    $saved = [IO.File]::ReadAllText($export) | ConvertFrom-Json
    if ($saved.title -cne $payload.title) { throw '[--muted] O relatório salvo difere da revisão enviada.' }
    # Emulate the deployed backend's filename sanitation and 500,000-character cap,
    # then run the recovery helper delivered with the Gist and compare the bytes.
    $restored = Join-Path $data 'gist'
    $null = New-Item -ItemType Directory -Path $restored
    foreach ($file in $payload.rawFiles) {
        $name = $file.name -replace '[^a-zA-Z0-9._-]', '_'
        if ($file.content.Length -gt 500000) { throw '[--muted] Uma parte seria truncada pelo serviço.' }
        [IO.File]::WriteAllText((Join-Path $restored $name), $file.content, [Text.UTF8Encoding]::new($true))
    }
    & powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File (Join-Path $restored 'restaurar-anexos.ps1')
    if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $attachment).Hash -cne (Get-FileHash -LiteralPath (Join-Path $restored 'Anexos-recuperados\001-evidencia.bin')).Hash) {
        throw '[--muted] O arquivo binário perdeu dados no envio ou na recuperação.'
    }
    if (($saved.rawFiles | Where-Object name -EQ 'anexos-manifesto.json').content -cne ($payload.rawFiles | Where-Object name -EQ 'anexos-manifesto.json').content) { throw '[--muted] A exportação não preservou os anexos.' }
    Send-Logs
    $null = Wait-Control $title 'Relatório enviado com sucesso.'
    $null = Wait-Control $title 'Ver relatório no GitHub'
    $null = Wait-Control $title 'Ver logs anexados'
    $null = Wait-Control $title 'Baixar evidencia.bin'
    $null = Wait-Control $title 'Baixar image.png'
    $downloadedImage = Join-Path $data 'image-recebida.png'
    $imageResponse = Invoke-WebRequest -UseBasicParsing -Uri ($endpoint + '/attachments/abcdef0123456789/1') -OutFile $downloadedImage -PassThru
    if ($imageResponse.Headers['Content-Type'] -ne 'image/png' -or (Get-FileHash -LiteralPath $image).Hash -cne (Get-FileHash -LiteralPath $downloadedImage).Hash) { throw '[--muted] O link da imagem não entrega o arquivo PNG original.' }
    $downloadedBinary = Join-Path $data 'arquivo-recebido.bin'
    $null = Invoke-WebRequest -UseBasicParsing -Uri ($endpoint + '/attachments/abcdef0123456789/0') -OutFile $downloadedBinary
    if ((Get-FileHash -LiteralPath $attachment).Hash -cne (Get-FileHash -LiteralPath $downloadedBinary).Hash) { throw '[--muted] O link do arquivo não entrega os bytes originais.' }
    if ([IO.File]::ReadAllText((Join-Path $data 'issue-2.md')) -notmatch '!\[image\.png\]\(http') { throw '[--muted] A issue não inclui a imagem incorporada.' }
    Assert-Requests 2
    Wait-Absent $title 'Anexar arquivos'
    Click-Control $title 'Fechar envio de logs'
    Click-Control $title 'Editar perfil'
    $null = Wait-Control $title 'Salvar configurações'
    # Select the settings footer action, after the header's identically named button.
    Send-Logs
    $null = Wait-Control $title 'Relatório enviado com sucesso.'
    Click-Control $title 'Novo relatório'
    $null = Wait-Control $title 'Título do problema'
    if ((Field 'Título do problema').Current.Value -cne '') { throw '[--muted] Novo relatório não limpou o título.' }
    Wait-Absent $title 'evidencia.bin (700000 bytes)'
    Assert-Requests 2
    Set-Field 'Título do problema' 'P2P sem anexos'
    Set-Field 'Descrição do problema' 'Quero relatar a conexão usando apenas os logs automáticos.'
    Send-Logs
    $null = Wait-Control $title 'Relatório enviado com sucesso.'
    Assert-Requests 3
    $automatic = [IO.File]::ReadAllText((Join-Path $data 'request-3.json')) | ConvertFrom-Json
    if ($automatic.body -or !$automatic.logSummaries -or !($automatic.rawFiles | Where-Object name -EQ 'p2p-conectividade.jsonl')) {
        throw '[--muted] O envio sem anexos não preserva os logs P2P e o vínculo do pacote com a issue.'
    }
    Click-Control $title 'Fechar envio de logs'
    Write-Output '[--muted] Envio direto sem revisão: validação, erro HTTP, salvar, nova tentativa e comprovante de lira-clean passaram.'
    Write-Output '[--muted] Anexo binário recuperado com o mesmo SHA-256 após o limite de partes do serviço; remover, rejeitar arquivo grande e preservar na exportação passaram.'
    Write-Output '[--muted] Links reais de download e imagem PNG incorporada na issue: arquivos recebidos por HTTP conferidos pelo SHA-256.'
    if (!$UseMouse) { Write-Output '[--muted] Sem mover o mouse. O arrastar e soltar também é coberto por eventos de drop nos testes Rust; a passagem OLE real usa -UseMouse.' }
} catch {
    $failure = $_
    $keepFailureArtifacts = $true
    try {
        $window = Find-Named $desktop $children $title
        if ($window) {
            $dump = @($window.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
                ForEach-Object { "UI: {0} enabled={1}" -f $_.Current.Name, $_.Current.IsEnabled })
            $dump | Set-Content -LiteralPath (Join-Path $data 'ui.txt') -Encoding UTF8
            $dump | Write-Output
        }
    } catch { Write-Warning '[--muted] A árvore de acessibilidade mudou durante a coleta da falha.' }
    Write-Warning "[--muted] Evidências da falha preservadas em $data"
    throw $failure
} finally {
    Close-Prototype $app
    if ($server -and !$server.HasExited) { $server.Kill(); $server.WaitForExit() }
    if (!$keepFailureArtifacts -and (Test-Path -LiteralPath $data)) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        $target = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path.TrimEnd('\') + '\'
        if ($resolved.StartsWith($target, [StringComparison]::OrdinalIgnoreCase)) { Remove-Item -LiteralPath $resolved -Recurse -Force }
    }
}
