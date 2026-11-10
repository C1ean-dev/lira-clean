param(
    [Parameter(Mandatory=$true)][string]$Adb,
    [Parameter(Mandatory=$true)][string]$Emulator,
    [Parameter(Mandatory=$true)][string]$AvdManager,
    [Parameter(Mandatory=$true)][string]$Node,
    [Parameter(Mandatory=$true)][string]$Relay,
    [Parameter(Mandatory=$true)][string]$Peer,
    [Parameter(Mandatory=$true)][string]$ReportDirectory
)
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'android-adb.ps1')
$root=Split-Path -Parent $PSScriptRoot
$avdRoot=Join-Path $root 'target/local-release/avds'
$name='LiraRelease_'+[Guid]::NewGuid().ToString('N')
$avd=Join-Path $avdRoot $name
$null=New-Item -ItemType Directory -Path $avd,$ReportDirectory -Force
$env:ANDROID_AVD_HOME=$avd
$process=$null
$serial=$null
$connected=$false
$adbServer=$null

function Find-EmulatorPort {
    param([string[]]$Devices)
    foreach($port in 5554..5680){
        if($port % 2 -ne 0 -or ($Devices -match "^emulator-$port\s")){continue}
        $console=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,$port)
        $transport=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,($port+1))
        $console.ExclusiveAddressUse=$true
        $transport.ExclusiveAddressUse=$true
        try {$console.Start();$transport.Start();return $port}
        catch [Net.Sockets.SocketException] {continue}
        finally {$console.Stop();$transport.Stop()}
    }
    throw 'Nenhuma porta disponivel para o emulador de teste.'
}

try {
    Write-Host '[--muted] Preparando servidor ADB com logs separados.'
    $adbServer=Start-ReleaseAdbServer $Adb $ReportDirectory
    $devices=@(& $Adb devices)
    if($LASTEXITCODE -ne 0){throw 'O adb nao iniciou.'}
    $port=Find-EmulatorPort $devices
    $serial="emulator-$port"
    'no' | & $AvdManager create avd --name $name --device pixel_6 --package 'system-images;android-35;google_apis;x86_64'
    if($LASTEXITCODE -ne 0){throw 'Falha ao criar o emulador exclusivo do teste.'}
    $process=Start-Process -FilePath $Emulator -WindowStyle Hidden -PassThru `
        -ArgumentList @('-avd',$name,'-port',"$port",'-no-window','-noaudio','-no-snapshot','-no-boot-anim','-gpu','swiftshader','-cores','4','-memory','2048','-camera-back','none','-camera-front','none') `
        -RedirectStandardOutput (Join-Path $ReportDirectory 'emulator.log') `
        -RedirectStandardError (Join-Path $ReportDirectory 'emulator.err.log')
    Write-Host "[--muted] Aguardando emulador de teste $serial."
    $deadline=[DateTime]::UtcNow.AddMinutes(3)
    do {
        if($process.HasExited){throw "O emulador terminou na inicializacao. Consulte $ReportDirectory."}
        $devices=@(& $Adb devices)
        if($devices -match "^$serial\s+device\s*$"){
            $identity=@(& $Adb -s $serial emu avd name)
            if($LASTEXITCODE -eq 0 -and $identity -contains $name){$connected=$true;break}
        }
        Start-Sleep -Milliseconds 700
    } while([DateTime]::UtcNow -lt $deadline)
    if(!$connected){throw "O adb nao encontrou o emulador criado para esta execucao. Consulte $ReportDirectory."}
    $env:ANDROID_SERIAL=$serial
    $env:ADB=$Adb
    $env:LIRA_P2P_NODE=$Relay
    $env:LIRA_ANDROID_PEER=$Peer
    $env:LIRA_ANDROID_APK=Join-Path $root 'android/app/build/outputs/apk/debug/app-debug.apk'
    $env:LIRA_ANDROID_E2E_LOG_ROOT=$ReportDirectory
    & $Node (Join-Path $root 'tests/android.e2e.mjs')
    if($LASTEXITCODE -ne 0){throw "A interface Android falhou. Consulte $ReportDirectory."}
} finally {
    try {
        Write-Host '[--muted] Encerrando emulador exclusivo do teste Android.'
        if($connected){
            $identity=@(& $Adb -s $serial emu avd name 2>$null)
            if($identity -contains $name){& $Adb -s $serial emu kill | Out-Null}
        }
        if($process -and !$process.HasExited -and !$process.WaitForExit(15000)){$process.Kill();$null=$process.WaitForExit(5000)}
        $resolved=(Resolve-Path -LiteralPath $avd).Path
        $parent=(Resolve-Path -LiteralPath $avdRoot).Path
        if((Split-Path -Parent $resolved) -eq $parent -and (Split-Path -Leaf $resolved) -eq $name -and (!$process -or $process.HasExited)){
            Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction Continue
        }
    } finally {Stop-ReleaseAdbServer $adbServer}
}
Write-Host '[--muted] Android concluido; seguindo para empacotar o APK ARM64.'
