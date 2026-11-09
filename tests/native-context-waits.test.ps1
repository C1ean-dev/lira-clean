param([string]$Repository)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type @'
using System;
public static class ContextInput {
    public static int Clicks, AcceptFrom;
    public static bool MenuOpen, Fail;
    public static void RightClick(IntPtr window, int x, int y) {
        if (Fail) throw new InvalidOperationException("Input delivery failed");
        Clicks++;
        MenuOpen = Clicks >= AcceptFrom;
    }
}
'@
$tokens = $null; $parseErrors = $null
$suite = [Management.Automation.Language.Parser]::ParseFile((Join-Path $Repository 'tests/native-context.e2e.ps1'), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
$names = @('Editor','Open-Context','Menu-Click')
$definitions = @($suite.FindAll({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $names -contains $node.Name}, $true))
if ($definitions.Count -ne 3) { throw 'Context helpers missing.' }
# Only definitions are loaded; every window, control and input API below is fake.
foreach ($definition in $definitions) { . ([scriptblock]::Create($definition.Extent.Text)) }
$desktop = [pscustomobject]@{}
$children = [Windows.Automation.TreeScope]::Children
$descendants = [Windows.Automation.TreeScope]::Descendants
$title = 'Context fixture [--muted]'
$results = [Collections.Generic.List[string]]::new()
$edit = [pscustomobject]@{ Current = [pscustomobject]@{ BoundingRectangle = [pscustomobject]@{ X=10; Y=10; Width=300; Height=30 } } }
$window = [pscustomobject]@{ Current = [pscustomobject]@{ NativeWindowHandle=123 } }
$window | Add-Member ScriptMethod FindFirst { param($scope, $condition) $script:edit }
$invoke = [pscustomobject]@{}
$invoke | Add-Member ScriptMethod Invoke { $script:invocations++; [ContextInput]::MenuOpen=$false }
$button = [pscustomobject]@{ Current = [pscustomobject]@{ IsEnabled=$true } }
$button | Add-Member ScriptMethod TryGetCurrentPattern { param($pattern, [ref]$result) $result.Value=$script:invoke; return $true }
$items = [pscustomobject]@{ Count=1 }
$items | Add-Member ScriptMethod Item { param($index) $script:button }
$window | Add-Member ScriptMethod FindAll { param($scope, $condition) $script:items }
function Find-Named($Parent, $Scope, $Name) {
    if ($Name -eq $title) {
        $script:rootReads++
        if ($script:rootReads -eq 1) { return }
        return $script:window
    }
    if ($Name -eq 'Menu de contexto' -and [ContextInput]::MenuOpen) { return [pscustomobject]@{Menu=$true} }
}
function Wait-Absent($Window, $Name) {
    if ([ContextInput]::MenuOpen) { throw 'Action did not close its popup.' }
}
function Reset-Fixture {
    [ContextInput]::Clicks=0; [ContextInput]::AcceptFrom=1; [ContextInput]::MenuOpen=$false; [ContextInput]::Fail=$false
    $script:rootReads=0; $script:invocations=0; $script:button.Current.IsEnabled=$true
}

Reset-Fixture
[ContextInput]::AcceptFrom=2
$null = Open-Context 'Mensagem' -Field
if ([ContextInput]::Clicks -ne 2 -or ![ContextInput]::MenuOpen) { throw 'Missing menu opening was not retried and observed.' }
$null = Menu-Click 'Selecionar tudo'
if ($script:invocations -ne 1 -or [ContextInput]::MenuOpen) { throw 'Menu action did not invoke once and close.' }
$results.Add('opening-confirmed-after-dropped-input')

# Simulate dismissal between Open-Context and Menu-Click.
$null = Menu-Click 'Recortar'
if ($script:invocations -ne 2 -or [ContextInput]::Clicks -ne 3 -or [ContextInput]::MenuOpen) { throw 'Dismissed menu was not reopened on its original editor.' }
$results.Add('dismissed-menu-reopened-on-original-target')

Reset-Fixture
[ContextInput]::MenuOpen=$true
$script:rootReads=1
$script:button.Current.IsEnabled=$false
$disabledRejected=$false
try { $null = Menu-Click 'Selecionar tudo' -TimeoutSeconds 0.01 }
catch { $disabledRejected=$_.Exception.Message.Contains('Selecionar tudo') }
if (!$disabledRejected -or $script:invocations -ne 0 -or [ContextInput]::Clicks -ne 0) { throw 'Disabled action was bypassed or its menu was reopened.' }
$results.Add('disabled-action-remains-a-failure')

Reset-Fixture
[ContextInput]::Fail=$true
$deliveryRejected=$false
try { $null = Open-Context 'Mensagem' -Field } catch { $deliveryRejected=$_.Exception.Message.Contains('Input delivery failed') }
if (!$deliveryRejected -or $script:invocations -ne 0) { throw 'Input delivery failure was hidden.' }
$results.Add('input-delivery-error-propagated')
ConvertTo-Json -InputObject @($results) -Compress
