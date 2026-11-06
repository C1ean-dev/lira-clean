param([string]$Executable)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) { $Executable = Join-Path $root 'target\native-prototype\release\lira-native.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')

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
            if ($editor -and $editor.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)) {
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

$mika = 'Lira - Mika [--muted]'
$nara = 'Lira - Nara [--muted]'
$testRoot = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path
$data = Join-Path $testRoot ('lira-native-e2e-' + [Guid]::NewGuid().ToString('N'))
$app = $null
$source = $null
try {
    $source = Start-Process -FilePath $Executable -ArgumentList '--fonte-teste', '--mute-audio' -PassThru
    $null = Wait-Control 'Fonte nativa de teste' 'Imagem em movimento'
    $app = Start-Process -FilePath $Executable -ArgumentList @('--duas-contas', '--mute-audio', '--fixture-audio', '--dados', ('"{0}"' -f $data)) -PassThru
    $null = Wait-Control $mika 'Convidar Nara'
    $null = Wait-Control $nara 'Convidar Mika'
    Click-Control $mika 'Tema · Noite'
    Click-Control $mika 'Tema · Dia'
    Click-Control $mika 'Tema · Natureza'
    $null = Wait-Control $mika 'Tema · Noite'
    Set-Field $mika 'Mensagem' 'Teste pelo P2P nativo'
    Click-Control $mika 'Enviar mensagem'
    $null = Wait-Control $mika 'Mika: Teste pelo P2P nativo'
    $null = Wait-Control $nara 'Mika: Teste pelo P2P nativo'

    Click-Control $mika '[ Mika ]'
    Set-Field $mika 'Descrição' 'Perfil editado pela janela nativa'
    Click-Control $mika 'Salvar configurações'
    Wait-Absent $mika 'Salvar configurações'

    Click-Control $mika '+'
    Set-Field $mika 'Nome do grupo' 'Grupo nativo'
    Set-Field $mika 'Código do grupo' 'grupo-nativo'
    Click-Control $mika 'Confirmar grupo'
    $null = Wait-Control $mika 'Grupo nativo'
    Click-Control $nara '+'
    Set-Field $nara 'Código do grupo' 'grupo-nativo'
    Click-Control $nara 'Confirmar grupo'
    $null = Wait-Control $nara 'grupo-nativo'
    Click-Control $mika 'Criar canal'
    Set-Field $mika 'Código do canal' 'midia'
    Click-Control $mika 'Confirmar canal'
    Click-Control $nara '# midia'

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

    Click-Control $mika 'Convidar Nara'
    Click-Control $nara '[ LIRA ]'
    Click-Control $nara 'Aceitar Mika'
    Click-Control $nara 'Mika · Online'
    $null = Wait-Control $nara 'Perfil editado pela janela nativa'
    Click-Control $mika '[ LIRA ]'
    Click-Control $mika 'Nara · Online'
    Set-Field $mika 'Mensagem' 'Mensagem privada nativa'
    Click-Control $mika 'Enviar mensagem'
    $null = Wait-Control $nara 'Mika: Mensagem privada nativa'

    Click-Control $mika 'Entrar na chamada privada'
    Click-Control $nara 'Entrar na chamada privada'
    $null = Wait-Control $mika 'Chamada conectada · 1 pares'
    $null = Wait-Control $nara 'Chamada conectada · 1 pares'
    $null = Wait-Control $nara 'Microfone de Mika silenciado'
    Click-Control $mika 'Compartilhar tela'
    Click-Control $mika 'Atualizar janelas'
    $null = Wait-Control $mika 'Tela 1'
    Click-Control $mika 'Fonte nativa de teste'
    Click-Control $mika 'Compartilhar áudio da fonte'
    Click-Control $mika 'Iniciar compartilhamento'
    $null = Wait-Control $nara 'Tela de Mika'
    $null = Wait-Control $nara 'Som da janela recebido'
    $null = Wait-Control $nara 'Microfone de Mika silenciado'
    Click-Control $mika 'Parar compartilhamento'
    Wait-Absent $nara 'Tela de Mika'
    Write-Output '[--muted] Chat, perfil, grupos, canais, amizade, mensagem privada, chamadas e mídia P2P passaram.'
} finally {
    Close-Prototype $app
    Close-Prototype $source
    if (Test-Path -LiteralPath $data) {
        $resolved = (Resolve-Path -LiteralPath $data).Path
        if ($resolved.StartsWith($testRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

