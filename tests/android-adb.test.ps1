param([string]$Repository,[string]$Fixture,[switch]$Worker,[switch]$FailJourney)
$ErrorActionPreference='Stop'
. (Join-Path $Repository 'scripts/android-adb.ps1')
if($Worker){
    $server=Start-ReleaseAdbServer (Join-Path $Fixture 'adb-fixture.exe') $Fixture
    try {
        if($server.Process.HasExited -or $env:ANDROID_ADB_SERVER_PORT -ne "$($server.Port)" -or $env:ADB_SERVER_SOCKET -ne "tcp:localhost:$($server.Port)"){throw 'Server not ready or not isolated.'}
        Write-Output 'ANDROID_UI_PASSED'
        if($FailJourney){throw 'ANDROID_JOURNEY_FAILED'}
    } finally {Stop-ReleaseAdbServer $server}
    Write-Output 'ANDROID_WRAPPER_RETURNED'
    exit 0
}
# A console fixture holds its inherited output open until explicitly stopped.
# This never starts adb, an emulator, a window, or accesses Android devices.
$directory=Join-Path $Repository ('target/adb-output with spaces-'+[Guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $directory -Force
$env:LIRA_ADB_FIXTURE=$directory
$exe=Join-Path $directory 'adb-fixture.exe'
Add-Type -OutputAssembly $exe -OutputType ConsoleApplication -TypeDefinition @'
using System;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Threading;
public static class AdbFixture {
    public static int Main(string[] args) {
        string root=Environment.GetEnvironmentVariable("LIRA_ADB_FIXTURE");
        File.WriteAllText(Path.Combine(root,"server.pid"),Process.GetCurrentProcess().Id.ToString());
        string mode=Environment.GetEnvironmentVariable("LIRA_ADB_FIXTURE_MODE");
        if(mode=="fail") return 7;
        if(mode=="slow") {Thread.Sleep(15000);return 0;}
        int port=int.Parse(args[1].Substring(args[1].LastIndexOf(':')+1));
        var listener=new TcpListener(IPAddress.Loopback,port);
        listener.Start();
        Console.WriteLine("server-output");
        Console.Error.WriteLine("server-error");
        Thread.Sleep(15000);
        listener.Stop();
        return 0;
    }
}
'@
$results=[Collections.Generic.List[string]]::new()
$previousSocket=$env:ADB_SERVER_SOCKET;$previousPort=$env:ANDROID_ADB_SERVER_PORT
try {
    $env:ADB_SERVER_SOCKET='tcp:localhost:15037';$env:ANDROID_ADB_SERVER_PORT='15037'
    $env:LIRA_ADB_FIXTURE_MODE='ok'
    # Same native pipeline/capture used by the public release runner. Forgetting
    # to stop the owned server holds this call open until the fixture's deadline.
    function Invoke-FixtureWrapper([switch]$Fail){
        $ErrorActionPreference='Continue'
        $arguments=@('-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',$PSCommandPath,'-Repository',$Repository,'-Fixture',$directory,'-Worker')
        if($Fail){$arguments+='-FailJourney'}
        $output=@(& powershell.exe @arguments 2>&1)
        return @{Code=$LASTEXITCODE;Output=$output}
    }
    $run=Invoke-FixtureWrapper
    if($run.Code -ne 0 -or $run.Output -notcontains 'ANDROID_UI_PASSED' -or $run.Output -notcontains 'ANDROID_WRAPPER_RETURNED'){throw "Wrapper failed: $($run.Output)"}
    function Assert-FixtureStopped {
        $serverId=[int][IO.File]::ReadAllText((Join-Path $directory 'server.pid'))
        if(Get-Process -Id $serverId -ErrorAction SilentlyContinue){throw "Fixture server $serverId leaked."}
        if($env:ADB_SERVER_SOCKET -ne 'tcp:localhost:15037' -or $env:ANDROID_ADB_SERVER_PORT -ne '15037'){throw 'Caller ADB environment changed.'}
    }
    Assert-FixtureStopped
    $results.Add('pipeline-returns-after-owned-server-exits')
    $run=Invoke-FixtureWrapper -Fail
    if($run.Code -eq 0 -or ($run.Output -join ' ') -notmatch 'ANDROID_JOURNEY_FAILED'){throw 'Journey failure was not propagated.'}
    Assert-FixtureStopped
    $results.Add('journey-failure-cleans-server')
    $env:LIRA_ADB_FIXTURE_MODE='fail'
    $failed=$false
    try {Start-ReleaseAdbServer $exe $directory}catch {if($_.Exception.Message -notmatch 'codigo 7'){throw};$failed=$true}
    if(!$failed){throw 'Startup failure was ignored.'}
    Assert-FixtureStopped
    $results.Add('startup-failure')
    $env:LIRA_ADB_FIXTURE_MODE='slow'
    $expired=$false
    try {Start-ReleaseAdbServer $exe $directory -TimeoutMilliseconds 150}catch {if($_.Exception.Message -notmatch 'prazo'){throw};$expired=$true}
    if(!$expired){throw 'Startup deadline was ignored.'}
    Assert-FixtureStopped
    $results.Add('startup-deadline')
} finally {
    $env:ADB_SERVER_SOCKET=$previousSocket;$env:ANDROID_ADB_SERVER_PORT=$previousPort
    Remove-Item Env:LIRA_ADB_FIXTURE,Env:LIRA_ADB_FIXTURE_MODE -ErrorAction SilentlyContinue
}
ConvertTo-Json -InputObject @($results.ToArray()) -Compress
