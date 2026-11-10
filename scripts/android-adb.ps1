function Stop-ReleaseAdbServer($Server){
    if(!$Server){return}
    try {
        if(!$Server.Process.HasExited){
            $Server.Process.Kill()
            if(!$Server.Process.WaitForExit(3000)){throw 'O servidor ADB exclusivo nao encerrou no prazo.'}
        }
    } finally {
        $Server.Process.Dispose()
        $env:ADB_SERVER_SOCKET=$Server.PreviousSocket
        $env:ANDROID_ADB_SERVER_PORT=$Server.PreviousPort
        $env:ADB_LOCAL_TRANSPORT_MAX_PORT=$Server.PreviousScan
    }
}

function Start-ReleaseAdbServer {
    param([string]$Adb,[string]$ReportDirectory,[int]$TimeoutMilliseconds=15000)
    $reservation=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
    try {$reservation.Start();$port=$reservation.LocalEndpoint.Port}
    finally {$reservation.Stop()}
    $socket="tcp:localhost:$port"
    $server=@{PreviousSocket=$env:ADB_SERVER_SOCKET;PreviousPort=$env:ANDROID_ADB_SERVER_PORT;PreviousScan=$env:ADB_LOCAL_TRANSPORT_MAX_PORT;Port=$port;Process=$null}
    # Run the server in the foreground and keep its exact process handle. An
    # auto-started daemon can inherit the release output pipe and hold EOF open
    # long after the UI test and emulator exit. Never stop the user's shared ADB.
    # The emulator registers itself with our server. Do not scan or take over
    # unrelated emulators or USB devices used by Android Studio/the user.
    $env:ADB_LOCAL_TRANSPORT_MAX_PORT='0'
    $server.Process=Start-Process -FilePath $Adb -WindowStyle Hidden -PassThru `
        -ArgumentList @('-L',$socket,'--one-device',('LiraRelease_'+[Guid]::NewGuid().ToString('N')),'server','nodaemon') `
        -RedirectStandardOutput (Join-Path $ReportDirectory 'adb-server.log') `
        -RedirectStandardError (Join-Path $ReportDirectory 'adb-server.err.log')
    $null=$server.Process.Handle
    try {
        $deadline=[DateTime]::UtcNow.AddMilliseconds($TimeoutMilliseconds)
        do {
            if($server.Process.HasExited){throw "O servidor ADB falhou (codigo $($server.Process.ExitCode)). Consulte adb-server.err.log."}
            $client=[Net.Sockets.TcpClient]::new()
            try {
                $pending=$client.ConnectAsync('127.0.0.1',$port)
                if($pending.Wait(100) -and $client.Connected){
                    $env:ADB_SERVER_SOCKET=$socket
                    $env:ANDROID_ADB_SERVER_PORT="$port"
                    return $server
                }
            } catch {} finally {$client.Dispose()}
            Start-Sleep -Milliseconds 25
        } while([DateTime]::UtcNow -lt $deadline)
        throw 'O servidor ADB nao iniciou no prazo. Consulte adb-server.err.log.'
    } catch {Stop-ReleaseAdbServer $server;throw}
}

function Find-ReleaseEmulatorPort {
    param([string[]]$Devices)
    # Shared ADB scans through 5585, with a special Wear probe at 5601.
    # A private test emulator must stay outside those automatic probes.
    foreach($port in 5602..5680){
        if($port % 2 -ne 0 -or ($Devices -match "^emulator-$port\s")){continue}
        $console=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,$port)
        $transport=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,($port+1))
        $console.ExclusiveAddressUse=$true;$transport.ExclusiveAddressUse=$true
        try {$console.Start();$transport.Start();return $port}
        catch [Net.Sockets.SocketException] {continue}
        finally {$console.Stop();$transport.Stop()}
    }
    throw 'Nenhuma porta disponivel para o emulador exclusivo do teste.'
}
