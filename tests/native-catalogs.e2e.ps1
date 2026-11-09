param([Parameter(Mandatory=$true)][string]$Executable)
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type -AssemblyName System.Windows.Forms
$Executable=(Resolve-Path -LiteralPath $Executable).Path
$root=Split-Path -Parent $PSScriptRoot
$data=Join-Path $root ('target\catalogs-e2e-'+[Guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $data -Force
$processes=@();$fixture=$null;$relay=$null;$previousClipboard=[Windows.Forms.Clipboard]::GetDataObject();$invite=''
$mika='Lira Clean Nativo — Mika [--muted]';$nara='Lira Clean Nativo — Nara [--muted]'
function Set-CatalogField([string]$Window,[string]$Name,[string]$Text) {
  $condition=[Windows.Automation.AndCondition]::new([Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,$Name),[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::Edit))
  $deadline=[DateTime]::UtcNow.AddSeconds(10)
  do{
    $editor=(Find-Named $desktop $children $Window).FindFirst($descendants,$condition)
    if($editor -and $editor.Current.IsEnabled){$pattern=$editor.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern);$pattern.SetValue($Text);if($pattern.Current.Value -ceq $Text){return}}
    Start-Sleep -Milliseconds 100
  }while([DateTime]::UtcNow -lt $deadline)
  throw "[--muted] Campo '$Name' não recebeu o valor."
}
function Wait-CatalogControl([string]$Window,[string]$Name){
  $deadline=[DateTime]::UtcNow.AddSeconds(45)
  do{$element=Find-Named (Find-Named $desktop $children $Window) $descendants $Name;if($element){return $element};Start-Sleep -Milliseconds 150}while([DateTime]::UtcNow -lt $deadline)
  throw "[--muted] '$Name' ausente em '$Window'."
}
function Start-CatalogParticipant([string]$Name,[string]$Catalog=''){
  $arguments=@('--nome',$Name,'--dados',('"{0}"' -f (Join-Path $data $Name)),'--mute-audio','--fixture-audio','--no-discovery','--p2p-relay-only','--p2p-listen','/ip4/127.0.0.1/udp/0/quic-v1')
  if($Catalog){$arguments+=@('--fixture-catalog-url',$Catalog)}
  Start-Process -FilePath $Executable -ArgumentList $arguments -PassThru -RedirectStandardOutput (Join-Path $data "$Name.log") -RedirectStandardError (Join-Path $data "$Name.err")
}
function Open-CatalogSettings([string]$Window){Click-Control $Window 'Editar perfil';Click-Control $Window 'Rede P2P e catálogos';$null=Wait-Control $Window 'Fontes de descoberta'}
function Close-CatalogSettings([string]$Window){Click-Control $Window 'Fechar rede P2P';Click-Control $Window 'Close window'}
function Send-CatalogChat([string]$Window,[string]$Receiver,[string]$Name,[string]$Text){Set-CatalogField $Window 'Mensagem' $Text;Click-Control $Window 'Enviar mensagem';$null=Wait-CatalogControl $Receiver "${Name}: $Text"}
try{
  $listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0);$listener.Start();$port=$listener.LocalEndpoint.Port;$listener.Stop()
  $fixture=Start-Process -WindowStyle Hidden -FilePath (Get-Command node.exe).Source -ArgumentList @(('"{0}"' -f (Join-Path $PSScriptRoot 'fixtures\native-catalog-server.cjs')),('"{0}"' -f $data),$port) -PassThru -RedirectStandardError (Join-Path $data 'catalog.err')
  $deadline=[DateTime]::UtcNow.AddSeconds(10)
  while(!(Test-Path (Join-Path $data 'relay-address.txt'))){if([DateTime]::UtcNow -gt $deadline){throw '[--muted] Catálogos de teste não iniciaram.'};Start-Sleep -Milliseconds 100}
  $first=Get-Content (Join-Path $data 'endpoint-1.txt') -Raw;$second=Get-Content (Join-Path $data 'endpoint-2.txt') -Raw
  $relayAddress=Get-Content (Join-Path $data 'relay-address.txt') -Raw
  $relayExecutable=Join-Path (Split-Path -Parent $Executable) 'lira-p2p-node.exe'
  $relay=Start-Process -WindowStyle Hidden -FilePath $relayExecutable -ArgumentList @('--data',('"{0}"' -f (Join-Path $data 'relay')),'--listen',"/ip4/127.0.0.1/tcp/$port/ws",'--advertise',$relayAddress,'--catalog-url',$first) -PassThru -RedirectStandardOutput (Join-Path $data 'relay.log') -RedirectStandardError (Join-Path $data 'relay.err')
  $creator=Start-CatalogParticipant 'Mika' $first;$processes+=$creator
  $null=Wait-Control $mika 'Ainda sem mensagens';Open-CatalogSettings $mika
  $null=Wait-Control $mika 'A sincronização é automática quando o catálogo muda.'
  $null=Wait-CatalogControl $mika 'Nós no catálogo local: 1'
  Click-Control $mika 'Catálogo local';$null=Wait-Control $mika 'Capacidade: relay';Click-Control $mika 'Catálogo local'
  Set-CatalogField $mika 'Novo endpoint de catálogo' $second;Click-Control $mika 'Adicionar catálogo';$null=Wait-Control $mika 'Catálogo adicionado. Salve para aplicar.';Click-Control $mika 'Salvar rede P2P'
  $null=Wait-Control $mika 'Configurações de rede salvas.'
  Click-Control $mika 'Oferecer relay público quando acessível';Click-Control $mika 'Salvar rede P2P'
  $null=Wait-CatalogControl $mika 'Relay público desativado';Close-CatalogSettings $mika
  Click-Control $mika 'Criar grupo';Set-CatalogField $mika 'Nome do grupo' 'Sala pelo catálogo';Click-Control $mika 'Confirmar grupo';$null=Wait-Control $mika 'Sala pelo catálogo'
  $deadline=[DateTime]::UtcNow.AddSeconds(10)
  do{Click-Control $mika 'Copiar convite';$invite=[Windows.Forms.Clipboard]::GetText();if($invite.StartsWith('lira://join/v3/')){break};Start-Sleep -Milliseconds 100}while([DateTime]::UtcNow -lt $deadline)
  if(!$invite.StartsWith('lira://join/v3/')){throw '[--muted] O convite não carrega os catálogos.'}
  # Publish to Nara's source only. Mika must forward the room update to the
  # first source automatically, without a manual sync or configuration change.
  $deadline=[DateTime]::UtcNow.AddSeconds(12)
  do{
    $log=Get-Item (Join-Path $data 'requests.jsonl')
    if(([DateTime]::UtcNow-$log.LastWriteTimeUtc).TotalSeconds -ge 2){break}
    Start-Sleep -Milliseconds 100
  }while([DateTime]::UtcNow -lt $deadline)
  if(([DateTime]::UtcNow-$log.LastWriteTimeUtc).TotalSeconds -lt 2){throw '[--muted] Os catálogos não estabilizaram antes da atualização.'}
  $update=Get-Content (Join-Path $data 'update.json') -Raw
  $null=Invoke-RestMethod -Uri $second -Method Post -ContentType 'application/json' -Body $update
  Click-Control $mika 'Entrar na chamada'
  $guest=Start-CatalogParticipant 'Nara' $second;$processes+=$guest;$null=Wait-Control $nara 'Ainda sem mensagens'
  Open-CatalogSettings $nara;$null=Wait-CatalogControl $nara 'Nós no catálogo local: 2';Close-CatalogSettings $nara
  Click-Control $nara 'Entrar com convite';Set-CatalogField $nara 'Link de convite' $invite;Click-Control $nara 'Confirmar grupo'
  Click-Control $mika 'Conexão P2P';Click-Control $nara 'Conexão P2P';$null=Wait-CatalogControl $mika 'Conectado via relay';$null=Wait-CatalogControl $nara 'Conectado via relay'
  Click-Control $mika 'Usuários do grupo';$null=Wait-CatalogControl $mika 'Nara';Click-Control $mika 'Usuários do grupo'
  Open-CatalogSettings $mika;$null=Wait-CatalogControl $mika 'Nós no catálogo local: 2';Close-CatalogSettings $mika
  $payload=($update|ConvertFrom-Json).nodes[0].payload
  $deadline=[DateTime]::UtcNow.AddSeconds(15)
  do{
    $forwarded=@(Get-Content (Join-Path $data 'requests.jsonl')|ForEach-Object {$_|ConvertFrom-Json}|Where-Object {$_.source -eq 1 -and $_.method -eq 'POST' -and $payload -in $_.body.nodes.payload})
    if($forwarded.Count){break};Start-Sleep -Milliseconds 100
  }while([DateTime]::UtcNow -lt $deadline)
  if(!$forwarded.Count){throw '[--muted] A atualização recebida na sala não foi sincronizada automaticamente.'}
  Start-Sleep -Seconds 3
  $forwarded=@(Get-Content (Join-Path $data 'requests.jsonl')|ForEach-Object {$_|ConvertFrom-Json}|Where-Object {$_.source -eq 1 -and $_.method -eq 'POST' -and $payload -in $_.body.nodes.payload})
  if($forwarded.Count -ne 1){throw '[--muted] O anúncio ficou em um ciclo de reenvio entre os catálogos.'}
  [IO.File]::WriteAllText((Join-Path $data 'stop-catalogs'),'offline')
  Send-CatalogChat $mika $nara 'Mika' 'Entramos com o catálogo fora do ar'
  foreach($name in @('Mika','Nara')) {
    $profile=Get-Content (Join-Path $data "$name\profile\profile.json") -Raw|ConvertFrom-Json
    if(@($profile.contacts.PSObject.Properties).Count){throw '[--muted] A sala não deve depender de solicitações de amizade.'}
  }
  Click-Control $nara 'Entrar na chamada';$null=Wait-CatalogControl $mika 'Chamada conectada · 1 pares'
  Click-Control $mika 'Ativar microfone';$null=Wait-CatalogControl $nara 'Voz de Mika recebida';Click-Control $mika 'Silenciar microfone';$null=Wait-CatalogControl $nara 'Microfone de Mika silenciado'
  Click-Control $nara 'Ativar microfone';$null=Wait-CatalogControl $mika 'Voz de Nara recebida';Click-Control $nara 'Silenciar microfone'
  Close-Prototype $creator;$creator=Start-CatalogParticipant 'Mika' $first;$processes+=$creator
  $null=Wait-Control $mika 'Sala pelo catálogo';Click-Control $mika 'Sala pelo catálogo';Click-Control $mika 'Conexão P2P';$null=Wait-CatalogControl $mika 'Conectado via relay'
  Send-CatalogChat $mika $nara 'Mika' 'O cache sobreviveu ao reinício'
  $events=Get-Content (Join-Path $data 'Mika\profile\logs\lira-native.jsonl') | ForEach-Object {$_|ConvertFrom-Json}
  if(!($events|Where-Object {$_.event -eq 'p2p-connected' -and $_.detail -match 'route=relay; transport=ws'})){throw '[--muted] A conexão não utilizou o relay WebSocket.'}
  Open-CatalogSettings $mika;$null=Wait-CatalogControl $mika 'Nós no catálogo local: 2';$null=Wait-Control $mika 'Remover catálogo 3';$null=Wait-Control $mika 'Relay público desativado'
  $saved=Get-Content (Join-Path $data 'Mika\profile\p2p-catalogs.json') -Raw|ConvertFrom-Json
  if($saved.sources.Count -ne 3 -or $saved.offer_relay){throw '[--muted] A configuração dos catálogos não persistiu.'}
  Click-Control $mika 'Remover catálogo 3';Click-Control $mika 'Salvar rede P2P';$null=Wait-Control $mika 'Configurações de rede salvas.'
  $saved=Get-Content (Join-Path $data 'Mika\profile\p2p-catalogs.json') -Raw|ConvertFrom-Json
  if($saved.sources.Count -ne 2){throw '[--muted] A remoção do catálogo não foi aplicada.'}
  $requests=Get-Content (Join-Path $data 'requests.jsonl') -Raw
  if($requests.Contains('lira://') -or $requests.Contains('internet/') -or $requests.Contains('Sala pelo catálogo')){throw '[--muted] O catálogo recebeu dados privados de sala.'}
  if($requests -notmatch '"method":"GET"' -or $requests -notmatch '"method":"POST"' -or $requests -notmatch '"source":2'){throw '[--muted] As fontes não receberam consulta e anúncio.'}
  Write-Output '[--muted] Sincronização automática de atualizações da sala sem reenvios repetidos, catálogos na configuração, relay WS pelo convite, chat offline, cache após reinício e privacidade passaram.'
}finally{
  foreach($process in $processes){Close-Prototype $process}
  foreach($process in @($fixture,$relay)){if($process -and !$process.HasExited){$process.Kill();$process.WaitForExit()}}
  if($invite -and [Windows.Forms.Clipboard]::GetText() -ceq $invite){try{if($previousClipboard){[Windows.Forms.Clipboard]::SetDataObject($previousClipboard,$true,10,100)}else{[Windows.Forms.Clipboard]::Clear()}}catch{Write-Warning '[--muted] Área de transferência ocupada durante restauração.'}}
}
