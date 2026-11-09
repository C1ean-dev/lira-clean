param([Parameter(Mandatory=$true)][string]$SignalingSource,[string]$Destination)
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
$SignalingSource=(Resolve-Path -LiteralPath $SignalingSource).Path
if(!$Destination){$Destination=Join-Path $root ('target\render-p2p-'+[Guid]::NewGuid().ToString('N'))}
if(Test-Path -LiteralPath $Destination){throw 'O destino deve ser uma pasta nova para preservar pacotes anteriores.'}
$serverFiles=@('package.json','package-lock.json','server.js','publicRooms.js','turnCredentials.js','issueReporter.js','reportAttachments.mjs','nativeUpdates.mjs','p2pCatalog.mjs','p2pRelay.mjs')
foreach($file in $serverFiles){if(!(Test-Path -LiteralPath (Join-Path $SignalingSource $file))){throw "Arquivo necessário no serviço: $file"}}
$null=New-Item -ItemType Directory -Path $Destination
$Destination=(Resolve-Path -LiteralPath $Destination).Path
$relay=Join-Path $Destination 'relay'
$null=New-Item -ItemType Directory -Path $relay
Copy-Item -LiteralPath (Join-Path $root 'Cargo.toml'),(Join-Path $root 'Cargo.lock') -Destination $relay
$nativeSource=Join-Path $relay 'src';$null=New-Item -ItemType Directory -Path $nativeSource
foreach($item in Get-ChildItem -LiteralPath (Join-Path $root 'src') -Force){if($item.Name -ne 'native-prototype'){Copy-Item -LiteralPath $item.FullName -Destination $nativeSource -Recurse}}
Copy-Item -LiteralPath (Join-Path $root 'ui') -Destination $relay -Recurse
foreach($file in $serverFiles){Copy-Item -LiteralPath (Join-Path $SignalingSource $file) -Destination $Destination}
Copy-Item -LiteralPath (Join-Path $root 'deploy\render\Dockerfile'),(Join-Path $root 'deploy\render\.dockerignore'),(Join-Path $root 'deploy\render\README.md') -Destination $Destination
Write-Output "Pacote Render preparado: $Destination"
Write-Output 'Dockerfile: Dockerfile; contexto: raiz do pacote; health check: /health.'
Write-Output 'A identidade do relay e o catálogo usam /var/lib/lira. Configure armazenamento persistente para manter a identidade após recriações do contêiner.'
