param([string]$Repository)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$tokens = $null
$parseErrors = $null
$suite = [Management.Automation.Language.Parser]::ParseFile((Join-Path $Repository 'tests/native-reports.e2e.ps1'), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
# Load only helper definitions. Never execute the suite, read a desktop root,
# launch the app, open devices or invoke a real automation provider.
$names = @('Test-ReportElementUnavailable', 'Wait-ReportPattern', 'Field', 'Set-Field', 'Send-Logs')
$definitions = @($suite.FindAll({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $names -contains $node.Name}, $true))
if ($definitions.Count -ne $names.Count) { throw 'Missing report helper definitions.' }
foreach ($definition in $definitions) { . ([scriptblock]::Create($definition.Extent.Text)) }
$desktop = [pscustomobject]@{}
$children = [Windows.Automation.TreeScope]::Children
$descendants = [Windows.Automation.TreeScope]::Descendants
$title = 'Reports fixture [--muted]'
$results = [Collections.Generic.List[string]]::new()

$value = [pscustomobject]@{}
$value | Add-Member ScriptMethod SetValue { param($text) $script:text = $text }
$value | Add-Member ScriptProperty Current {
    if ($script:staleValue) { $script:staleValue = $false; throw [Windows.Automation.ElementNotAvailableException]::new('Replaced field') }
    if ($script:delayedRead) { $script:delayedRead = $false; return [pscustomobject]@{ Value = '' } }
    [pscustomobject]@{ Value = $script:text }
}
$edit = [pscustomobject]@{ Current = [pscustomobject]@{ IsEnabled = $true } }
$edit | Add-Member ScriptMethod GetCurrentPattern {
    param($pattern)
    if ($script:stalePattern) { $script:stalePattern = $false; throw [Windows.Automation.ElementNotAvailableException]::new('Replaced element') }
    if ($script:providerError) { throw [InvalidOperationException]::new('Real provider error') }
    $script:value
}
$headerPattern = [pscustomobject]@{}
$headerPattern | Add-Member ScriptMethod Invoke { $script:headerClicks++ }
$formPattern = [pscustomobject]@{}
$formPattern | Add-Member ScriptMethod Invoke { $script:formClicks++ }
$header = [pscustomobject]@{ Current = [pscustomobject]@{ IsEnabled = $true } }
$header | Add-Member ScriptMethod GetCurrentPattern { param($pattern) $script:headerPattern }
$form = [pscustomobject]@{ Current = [pscustomobject]@{ IsEnabled = $true } }
$form | Add-Member ScriptMethod GetCurrentPattern {
    param($pattern)
    $script:formPatternQueries++
    if (!$this.Current.IsEnabled) { throw [InvalidOperationException]::new('Disabled button has no InvokePattern') }
    $script:formPattern
}
$collection = [pscustomobject]@{ Count = 2 }
$collection | Add-Member ScriptMethod Item { param($index) if ($index -eq 0) { $script:header } else { $script:form } }
$window = [pscustomobject]@{}
$window | Add-Member ScriptMethod FindFirst { param($scope, $condition) $script:edit }
$window | Add-Member ScriptMethod FindAll { param($scope, $condition) $script:collection }
function Find-Named($Parent, $Scope, $Name) {
    $script:lookups++
    if ($script:alwaysMissing -or $script:lookups -eq $script:missingLookup) { return }
    $script:window
}
function Reset-Fixture {
    $script:lookups = 0
    $script:missingLookup = 1
    $script:text = ''
    $script:headerClicks = 0
    $script:formClicks = 0
    $script:formPatternQueries = 0
    $script:alwaysMissing = $false
    $script:stalePattern = $false
    $script:staleValue = $false
    $script:delayedRead = $false
    $script:providerError = $false
    $script:form.Current.IsEnabled = $true
}

Reset-Fixture
$script:missingLookup = 2
$script:delayedRead = $true
Set-Field 'Mensagem' 'Private report fixture'
if ($script:text -cne 'Private report fixture' -or $script:lookups -lt 3) { throw 'Missing root during value verification was not retried.' }
$results.Add('missing-window-during-verification')

Reset-Fixture
$script:stalePattern = $true
$script:staleValue = $true
Set-Field 'Description' 'Reacquired after replacement'
if ($script:text -cne 'Reacquired after replacement' -or $script:lookups -lt 4) { throw 'Replaced elements were not reacquired.' }
$results.Add('replaced-elements')

Reset-Fixture
Send-Logs
if ($script:headerClicks -ne 0 -or $script:formClicks -ne 1) { throw 'Report submission must invoke the last matching button exactly once.' }
$script:form.Current.IsEnabled = $false
$disabledRejected = $false
try { Send-Logs } catch { $disabledRejected = $_.Exception.Message.Contains('desabilitado') }
if (!$disabledRejected -or $script:formClicks -ne 1 -or $script:formPatternQueries -ne 1) { throw 'Disabled report submission was invoked or its unsupported pattern was requested.' }
$results.Add('single-submit-and-disabled-button')

Reset-Fixture
$script:alwaysMissing = $true
$missingRejected = $false
try { $null = Wait-ReportPattern 'Missing field' ([Windows.Automation.ValuePattern]::Pattern) -Edit -TimeoutSeconds 0.01 }
catch { $missingRejected = $_.Exception.Message.Contains('Missing field') -and $_.Exception.Message.Contains($title) }
if (!$missingRejected) { throw 'A genuinely missing window must fail with the control name and window title.' }
$results.Add('missing-window-deadline')

Reset-Fixture
$script:missingLookup = 0
$script:providerError = $true
$providerRejected = $false
try { $null = Field 'Description' } catch { $providerRejected = $_.Exception.Message.Contains('Real provider error') }
if (!$providerRejected -or $script:lookups -ne 1) { throw 'A real provider failure was swallowed or retried.' }
$results.Add('real-provider-error')

ConvertTo-Json -InputObject @($results) -Compress
