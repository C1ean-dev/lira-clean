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
    }
}

function Start-ReleaseAdbServer {
    param([string]$Adb,[string]$ReportDirectory,[int]$TimeoutMilliseconds=15000)
    $reservation=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
    try {$reservation.Start();$port=$reservation.LocalEndpoint.Port}
    finally {$reservation.Stop()}
    $socket="tcp:localhost:$port"
    $server=@{PreviousSocket=$env:ADB_SERVER_SOCKET;PreviousPort=$env:ANDROID_ADB_SERVER_PORT;Port=$port;Process=$null}
    # Run the server in the foreground and keep its exact process handle. An
    # auto-started daemon can inherit the release output pipe and hold EOF open
    # long after the UI test and emulator exit. Never stop the user's shared ADB.
    $server.Process=Start-Process -FilePath $Adb -WindowStyle Hidden -PassThru `
        -ArgumentList @('-L',$socket,'server','nodaemon') `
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
