Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
. (Join-Path $PSScriptRoot 'native-clipboard.ps1')
$desktop = [Windows.Automation.AutomationElement]::RootElement
$children = [Windows.Automation.TreeScope]::Children
$descendants = [Windows.Automation.TreeScope]::Descendants

function Find-Named($Parent, [Windows.Automation.TreeScope]$Scope, [string]$Name) {
    if (!$Parent) { return }
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
    $Parent.FindFirst($Scope, $condition)
}

function Wait-Control([string]$Window, [string]$Name, [switch]$Enabled) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $element = Find-Named (Find-Named $desktop $children $Window) $descendants $Name
        if ($element -and (!$Enabled -or $element.Current.IsEnabled)) { return $element }
        Start-Sleep -Milliseconds 160
    } while ([DateTime]::UtcNow -lt $deadline)
    $rootWindow = Find-Named $desktop $children $Window
    if ($rootWindow) {
        $visible = $rootWindow.FindAll($descendants, [Windows.Automation.Condition]::TrueCondition) |
            ForEach-Object { if ($_.Current.Name -match '^(Outra conta desconectada|Chamada conectada|Entrar na chamada|Compartilhar janela com som|Som da janela ativo|Som da janela recebido|Imagem recebida)$') { "$($_.Current.Name) [$($_.Current.IsEnabled)]" } }
        Write-Warning ($visible -join ' | ')
    }
    throw "[--muted] Controle '$Name' ausente em '$Window'."
}

function Click-Control([string]$Window, [string]$Name) {
    $element = Wait-Control $Window $Name -Enabled
    Write-Output "[--muted] $Window > $Name"
    $pattern = $null
    if ($element.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
        $pattern.Invoke()
    } elseif ($element.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$pattern)) {
        $pattern.Select()
    } elseif ($element.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
        $pattern.Toggle()
    } elseif ($element.TryGetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$pattern)) {
        if ($pattern.Current.ExpandCollapseState -eq [Windows.Automation.ExpandCollapseState]::Expanded) { $pattern.Collapse() }
        else { $pattern.Expand() }
    } else {
        throw "[--muted] Controle '$Name' nao oferece uma acao acessivel."
    }
}

function Wait-Absent([string]$Window, [string]$Name) {
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    do {
        $rootWindow = Find-Named $desktop $children $Window
        if ($rootWindow -and !(Find-Named $rootWindow $descendants $Name)) { return }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "[--muted] '$Name' continuou na interface de '$Window'."
}

function Close-Prototype($Process) {
    if ($Process -and !$Process.HasExited) {
        $null = $Process.CloseMainWindow()
        if (!$Process.WaitForExit(3500)) {
            $Process.Kill()
            $Process.WaitForExit()
        }
    }
}

