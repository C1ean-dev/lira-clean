param([string]$Repository)
$ErrorActionPreference = 'Stop'
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ClipboardFixture {
    public static string Text;
    public static object Data;
    public static object Restored;
    public static int BusyReads, BusyWrites, Reads, Writes;
    public static string ChangedDuringWrite;
    public static bool RejectArguments;
    private static void Read() {
        Reads++;
        if (BusyReads-- > 0) throw new ExternalException("Clipboard busy", unchecked((int)0x800401D0));
    }
    private static void Write() {
        Writes++;
        if (RejectArguments) throw new ArgumentException("Invalid clipboard argument");
        if (BusyWrites-- > 0) {
            if (ChangedDuringWrite != null) Text = ChangedDuringWrite;
            throw new ExternalException("Clipboard busy", unchecked((int)0x800401D0));
        }
    }
    public static string GetText() { Read(); return Text; }
    public static object GetDataObject() { Read(); return Data; }
    public static void SetText(string text) { Write(); Text = text; }
    public static void SetDataObject(object data, bool copy, int retries, int delay) {
        if (!copy || retries != 0 || delay != 0) throw new ArgumentException("Unexpected restore policy");
        Write(); Restored = data;
    }
    public static void Clear() { Write(); Text = ""; }
    public static void Reset() {
        Text = ""; Data = null; Restored = null;
        BusyReads = BusyWrites = Reads = Writes = 0;
        ChangedDuringWrite = null; RejectArguments = false;
    }
}
'@
# Execute the actual helpers with only the platform provider substituted.
# No WinForms clipboard API, desktop surface or application is accessed.
$helpers = [IO.File]::ReadAllText((Join-Path $Repository 'tests/native-clipboard.ps1'))
if (!$helpers.Contains('[Windows.Forms.Clipboard]')) { throw 'Clipboard provider not found.' }
. ([scriptblock]::Create($helpers.Replace('[Windows.Forms.Clipboard]', '[ClipboardFixture]')))
$results = [Collections.Generic.List[string]]::new()

[ClipboardFixture]::Reset()
[ClipboardFixture]::BusyWrites = 2
Set-TestClipboardText 'Olá, você'
if ([ClipboardFixture]::Text -cne 'Olá, você' -or [ClipboardFixture]::Writes -ne 3) { throw 'Unicode write was not retried.' }
[ClipboardFixture]::BusyReads = 2
if ((Get-TestClipboardText) -cne 'Olá, você' -or [ClipboardFixture]::Reads -ne 3) { throw 'Unicode read was not retried.' }
$results.Add('unicode-read-and-write-after-contention')

[ClipboardFixture]::Reset()
$original = [pscustomobject]@{ Format = 'original formats' }
[ClipboardFixture]::Data = $original
[ClipboardFixture]::BusyReads = 1
if (![object]::ReferenceEquals((Get-TestClipboardData), $original)) { throw 'Snapshot changed the data object.' }
[ClipboardFixture]::Text = 'test-owned'
[ClipboardFixture]::BusyWrites = 2
Restore-TestClipboard $original -IfText @('test-owned')
if (![object]::ReferenceEquals([ClipboardFixture]::Restored, $original) -or [ClipboardFixture]::Writes -ne 3) { throw 'Restoring original formats was not retried.' }
$results.Add('original-data-preserved')

[ClipboardFixture]::Reset()
[ClipboardFixture]::Text = 'test-owned'
[ClipboardFixture]::BusyWrites = 1
[ClipboardFixture]::ChangedDuringWrite = 'new user content'
Restore-TestClipboard $original -IfText @('test-owned')
if ([ClipboardFixture]::Text -cne 'new user content' -or [ClipboardFixture]::Restored -or [ClipboardFixture]::Writes -ne 1) { throw 'A retry overwrote newer user content.' }
$results.Add('restore-rechecks-ownership')

[ClipboardFixture]::Reset()
[ClipboardFixture]::Text = 'test-owned'
Restore-TestClipboard $null -IfText @('test-owned')
if ([ClipboardFixture]::Text -cne '' -or [ClipboardFixture]::Writes -ne 1) { throw 'An originally empty clipboard was not restored.' }
$emptyText = Get-TestClipboardText
if ($null -eq $emptyText -or $emptyText -cne '') { throw 'An empty clipboard must remain an empty string.' }
$results.Add('empty-original-restored')

[ClipboardFixture]::Reset()
[ClipboardFixture]::BusyWrites = 1
$busyRejected = $false
try { Invoke-TestClipboard { [ClipboardFixture]::SetText('not written') } 'write fixture' -TimeoutSeconds 0 -RetryMilliseconds 0 }
catch { $busyRejected = $_.Exception.Message.Contains('write fixture') -and $_.Exception.Message.Contains('prazo') }
if (!$busyRejected -or [ClipboardFixture]::Writes -ne 1) { throw 'Contention did not fail at the deadline.' }
$results.Add('permanent-contention-deadline')

[ClipboardFixture]::Reset()
[ClipboardFixture]::RejectArguments = $true
$invalidRejected = $false
try { Set-TestClipboardText 'not written' } catch { $invalidRejected = $_.Exception.Message.Contains('Invalid clipboard argument') }
if (!$invalidRejected -or [ClipboardFixture]::Writes -ne 1) { throw 'An unrelated failure was hidden or retried.' }
$results.Add('unrelated-error-propagated')

foreach ($file in 'native-clipboard.ps1','native-uia.ps1','native-context.e2e.ps1','native-lira.e2e.ps1','native-room-host.e2e.ps1','native-catalogs.e2e.ps1') {
    $tokens = $null; $parseErrors = $null
    $null = [Management.Automation.Language.Parser]::ParseFile((Join-Path $Repository "tests/$file"), [ref]$tokens, [ref]$parseErrors)
    if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
}
ConvertTo-Json -InputObject @($results) -Compress
