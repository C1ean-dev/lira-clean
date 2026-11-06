param([string]$Executable)

$ErrorActionPreference = 'Stop'
if (!$Executable) {
    $root = Split-Path -Parent $PSScriptRoot
    $Executable = Join-Path $root 'target\native-prototype\release\lira-native-prototype.exe'
}
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot "native-uia.ps1")

$mika = 'Lira Nativo - Mika [--muted]'
$nara = 'Lira Nativo - Nara [--muted]'
$source = $null
$prototype = $null
try {
    $source = Start-Process -FilePath $Executable -ArgumentList '--fonte-teste', '--mute-audio' -PassThru
    $null = Wait-Control 'Fonte nativa de teste' 'Imagem em movimento'

    foreach ($useTone in @($true, $false)) {
        $arguments = @('--mute-audio')
        if ($useTone) { $arguments += '--fixture-audio' }
        $prototype = Start-Process -FilePath $Executable -ArgumentList $arguments -PassThru
        Click-Control $mika 'Entrar na chamada'
        Click-Control $nara 'Entrar na chamada'
        $null = Wait-Control $mika 'Chamada conectada'
        $null = Wait-Control $nara 'Chamada conectada'
        $null = Wait-Control $mika 'Microfone silenciado'
        $null = Wait-Control $nara 'Microfone remoto silenciado'
        Click-Control $mika 'Atualizar janelas'
        Click-Control $mika 'Fonte nativa de teste'
        Click-Control $mika 'Compartilhar janela com som'
        $null = Wait-Control $mika 'Som da janela ativo'
        $null = Wait-Control $nara 'Imagem recebida'
        if ($useTone) { $null = Wait-Control $nara 'Som da janela recebido' }
        $null = Wait-Control $nara 'Microfone remoto silenciado'
        Click-Control $mika 'Parar compartilhamento'
        $null = Wait-Control $nara 'Aguardando som da janela'
        Wait-Absent $nara 'Imagem recebida'
        Close-Prototype $prototype
        $prototype = $null
    }
    Write-Output '[--muted] Duas contas, captura de janela, abertura do WASAPI e sinal compartilhado com microfone silenciado passaram.'
} finally {
    Close-Prototype $prototype
    Close-Prototype $source
}

