param([Parameter(Mandatory=$true)][string]$Executable)
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'native-uia.ps1')
$Executable=(Resolve-Path -LiteralPath $Executable).Path
$root=Split-Path -Parent $PSScriptRoot
$data=Join-Path $root ('target\onboarding-e2e-'+[Guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $data -Force
$title='Lira Clean Nativo — Visitante [--muted]'
$process=$null
function Start-FirstProfile {
  Start-Process -FilePath $Executable -ArgumentList @('--dados',('"{0}"' -f $data),'--mute-audio','--fixture-audio','--no-discovery','--p2p-listen','/ip4/127.0.0.1/udp/0/quic-v1','--fixture-catalog-url','http://127.0.0.1:1/catalog') -PassThru -RedirectStandardOutput (Join-Path $data 'app.log') -RedirectStandardError (Join-Path $data 'app.err')
}
function Set-FirstName([string]$Value) {
  $condition=[Windows.Automation.AndCondition]::new([Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty,'Seu nome'),[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::Edit))
  $editor=(Find-Named $desktop $children $title).FindFirst($descendants,$condition)
  if(!$editor){throw '[--muted] Campo de nome ausente.'}
  $pattern=$editor.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
  $pattern.SetValue($Value)
  $deadline=[DateTime]::UtcNow.AddSeconds(5)
  do { if($pattern.Current.Value -ceq $Value){return};Start-Sleep -Milliseconds 100 } while([DateTime]::UtcNow -lt $deadline)
  throw '[--muted] O campo não recebeu o nome.'
}
try {
  $process=Start-FirstProfile
  $null=Wait-Control $title 'Como você quer ser chamado?'
  Set-FirstName '   '
  if((Wait-Control $title 'Continuar').Current.IsEnabled){throw '[--muted] Nome vazio habilitou a continuação.'}
  Set-FirstName 'Mika de teste';Click-Control $title 'Continuar'
  $null=Wait-Control $title 'Ainda sem mensagens';$null=Wait-Control $title 'Mika de teste'
  $profile=Get-Content (Join-Path $data 'profile\profile.json') -Raw|ConvertFrom-Json
  if(!$profile.profile.name_selected -or $profile.profile.name -cne 'Mika de teste'){throw '[--muted] Nome não foi salvo no perfil.'}
  Close-Prototype $process;
  $title='Lira Clean Nativo — Mika de teste [--muted]'
  $process=Start-FirstProfile
  $null=Wait-Control $title 'Ainda sem mensagens';$null=Wait-Control $title 'Mika de teste'
  Wait-Absent $title 'Como você quer ser chamado?'
  Write-Output '[--muted] Primeira abertura pede nome, recusa vazio e restaura a escolha sem repetir a tela.'
} finally { if($process){Close-Prototype $process} }
