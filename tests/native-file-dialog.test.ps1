param([string]$Repository)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type @'
using System;
public static class NativeFilePicker {
    public static bool Selected;
    public static int Confirmations, ReadyChecks, ReadyAt;
    public static bool SelectFile(IntPtr field, IntPtr button, string path) {
        if (field.ToInt64() != 11 || button.ToInt64() != 22 || path != "fixture.png") throw new ArgumentException("Wrong file controls");
        Confirmations++; Selected=true; return true;
    }
    public static bool ParentReady(IntPtr parent, IntPtr dialog) {
        if (parent.ToInt64() != 100 || dialog.ToInt64() != 200) throw new ArgumentException("Lost native window handle");
        ReadyChecks++; return ReadyChecks >= ReadyAt;
    }
}
'@
$tokens=$null;$parseErrors=$null
$suite=[Management.Automation.Language.Parser]::ParseFile((Join-Path $Repository 'tests/native-lira.e2e.ps1'),[ref]$tokens,[ref]$parseErrors)
if($parseErrors.Count){throw ($parseErrors|Out-String)}
$definition=$suite.Find({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Select-NativeFile'},$true)
if(!$definition){throw 'File picker helper missing.'}
# Load only the helper. Every native/UIA object below is simulated; this never
# opens a window, reads a desktop root, touches the mouse or invokes a real picker.
. ([scriptblock]::Create($definition.Extent.Text))
$desktop=[pscustomobject]@{}
$children=[Windows.Automation.TreeScope]::Children
$descendants=[Windows.Automation.TreeScope]::Descendants
$parent=[pscustomobject]@{Current=[pscustomobject]@{NativeWindowHandle=100}}
$field=[pscustomobject]@{Current=[pscustomobject]@{NativeWindowHandle=11}}
$confirm=[pscustomobject]@{Current=[pscustomobject]@{NativeWindowHandle=22}}
$dialog=[pscustomobject]@{}
$dialog | Add-Member ScriptProperty Current {
    if([NativeFilePicker]::Selected){throw [Windows.Automation.ElementNotAvailableException]::new('Dialog already destroyed')}
    [pscustomobject]@{NativeWindowHandle=200}
}
$dialog | Add-Member ScriptMethod FindFirst {
    param($scope,$condition)
    $script:controlQueries++
    if($script:controlQueries%2 -eq 1){$script:field}else{$script:confirm}
}
function Find-Named($Parent,$Scope,$Name){if($Name -eq 'Main fixture'){return $script:parent};if($Name -eq 'File fixture'){return $script:dialog}}
function Click-Control($Window,$Name){if($Window -ne 'Main fixture' -or $Name -ne 'Escolher avatar'){throw 'Wrong picker trigger'};$script:triggers++}
function Reset-Fixture {
    [NativeFilePicker]::Selected=$false;[NativeFilePicker]::Confirmations=0;[NativeFilePicker]::ReadyChecks=0;[NativeFilePicker]::ReadyAt=3
    $script:controlQueries=0;$script:triggers=0
}
$results=[Collections.Generic.List[string]]::new()
Reset-Fixture
Select-NativeFile 'Main fixture' 'Escolher avatar' 'File fixture' 'fixture.png'
if([NativeFilePicker]::ReadyChecks -ne 3 -or [NativeFilePicker]::Confirmations -ne 1 -or $script:triggers -ne 1){throw 'Queued confirmation returned before the parent became usable, or confirmation was repeated.'}
$results.Add('await-modal-close-without-reusing-destroyed-element')
Reset-Fixture
[NativeFilePicker]::ReadyAt=[int]::MaxValue
$rejected=$false
try{Select-NativeFile 'Main fixture' 'Escolher avatar' 'File fixture' 'fixture.png' -TimeoutSeconds 0.01}
catch{$rejected=$_.Exception.Message.Contains('File fixture') -and $_.Exception.Message.Contains('Main fixture')}
if(!$rejected -or [NativeFilePicker]::Confirmations -ne 1){throw 'A blocked parent must fail before subsequent UI actions.'}
$results.Add('blocked-parent-deadline')
ConvertTo-Json -InputObject @($results) -Compress
