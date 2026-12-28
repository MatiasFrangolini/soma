#requires -Version 7.0
param([Parameter(Mandatory)][string]$BinaryDirectory,[Parameter(Mandatory)][string]$Workspace,[Parameter(Mandatory)][string]$Jdk)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if(Test-Path -LiteralPath $Workspace){throw 'Use a fresh disposable workspace'}
$cli=Join-Path $BinaryDirectory 'soma-cli.exe'
$data=Join-Path $Workspace 'data dir'
$fixture=Join-Path $Workspace 'fixture'
$bin=Join-Path $Workspace 'bin'
New-Item -ItemType Directory -Path $data,$fixture,$bin -Force|Out-Null
$env:SOMA_HOME=$data
$env:PATH="$bin;$env:PATH"
$env:USERPROFILE=$Workspace
$env:MVND_HOME=$Workspace
foreach($key in 'MVND_PROPERTIES_PATH','MVND_OPTS','MAVEN_OPTS','MAVEN_ARGS','JAVA_TOOL_OPTIONS','JDK_JAVA_OPTIONS'){
    Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
}
$mvn=New-Item -ItemType Directory -Path (Join-Path $Workspace '.mvn')
function Assert([bool]$Condition,[string]$Description){if(-not $Condition){throw "FAIL: $Description"};Write-Output "PASS: $Description"}
function Call([string[]]$Arguments){
    $raw=& $cli @Arguments
    $code=$LASTEXITCODE
    try{$value=$raw|ConvertFrom-Json}catch{throw "Invalid CLI JSON ($code): $raw"}
    [pscustomobject]@{Code=$code;Value=$value}
}
function Alive([int]$Id){[bool](Get-Process -Id $Id -ErrorAction SilentlyContinue)}
function Wait-Until([scriptblock]$Condition){
    $deadline=[DateTime]::UtcNow.AddSeconds(20)
    while(-not (& $Condition)){if([DateTime]::UtcNow -ge $deadline){return $false};Start-Sleep -Milliseconds 100}
    $true
}
function Run([string]$Config,[string[]]$Extra=@(),[string]$Kind='build'){
    $result=(Call (@('jobs','submit','--path',$fixture,'--config',$Config,'--kind',$Kind,'--wait','--summary')+$Extra+@('--','compile'))).Value
    [pscustomobject]@{State=$result.state;Branch=$result.branch;Head=$result.head;Daemon=[int](Get-Content (Join-Path $fixture 'daemon.pid'));Args=(Get-Content (Join-Path $fixture 'last-args.txt') -Raw)}
}

Set-Content (Join-Path $fixture 'pom.xml') '<project><modelVersion>4.0.0</modelVersion><groupId>dev.soma</groupId><artifactId>daemon</artifactId><version>1</version></project>'
Set-Content (Join-Path $Workspace 'Idle.java') 'class Idle { public static void main(String[] a) throws Exception { Thread.sleep(300000); } }'
# A stand-in for mvnd: finds its daemon through the registry it receives, or starts one.
Set-Content (Join-Path $bin 'mvnd.cmd') "@set FAKE_MVND_ARGS=%*`r`n@pwsh -NoProfile -File `"%~dp0mvnd.ps1`"`r`n@exit /b %ERRORLEVEL%" -Encoding ascii
@'
$java=Join-Path $env:JAVA_HOME 'bin/java.exe'; $idle=Join-Path (Split-Path $PSScriptRoot) 'Idle.java'
# pwsh -File would split arguments at a colon, so the batch file hands over the raw line.
Set-Content last-args.txt ($env:FAKE_MVND_ARGS -replace '"','')
$storage=[regex]::Match($env:FAKE_MVND_ARGS,'-Dmvnd\.daemonStorage=([^"]+)').Groups[1].Value.Trim()
$registry=Join-Path $storage 'registry'
if(-not (Test-Path -LiteralPath $registry)){
    Set-Content -LiteralPath $registry (Start-Process $java -ArgumentList "`"$idle`"" -WindowStyle Hidden -PassThru).Id
}
Copy-Item -LiteralPath $registry daemon.pid
if($env:SOMA_TEST_MODE -eq 'leak'){Set-Content leak.pid (Start-Process $java -ArgumentList "`"$idle`"" -WindowStyle Hidden -PassThru).Id}
if($env:SOMA_TEST_MODE -eq 'hang'){Set-Content started.txt 1;Start-Sleep 300}
if($env:SOMA_TEST_MODE -eq 'fail'){Write-Output '[INFO] BUILD FAILURE';exit 1}
Write-Output '[INFO] BUILD SUCCESS'
'@|Set-Content (Join-Path $bin 'mvnd.ps1')
$configs=foreach($mode in 'pass','fail','leak','hang'){@{id=$mode;name=$mode;jdk=$Jdk;env=@{SOMA_TEST_MODE=$mode};inputs=@('pom.xml')}}
# Same environment as "pass" except for one value, as when two configurations use different databases.
$configs+=@{id='other';name='other';jdk=$Jdk;env=@{SOMA_TEST_MODE='pass';DB_URL='other'};inputs=@('pom.xml')}
@{schema_version=1;maven_daemon=$true;projects=@(@{id='daemon';name='Daemon Fixture';directory=$fixture;configs=@();test_configs=@($configs)})}|
    ConvertTo-Json -Depth 12|Set-Content -LiteralPath (Join-Path $data 'projects.json')

try{
    Assert ((Call @('validate')).Value.ok) 'Configuration with maven_daemon validates'
    git -C $fixture init -q -b fixture/daemon
    if($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath (Join-Path $fixture '.git/HEAD'))){throw 'Could not initialize Git fixture'}
    $first=Run 'pass'
    Assert ($first.Branch -eq 'fixture/daemon' -and -not $first.Head) 'A branch without a commit is still identified'
    Assert ($first.Args -match '(^| )-Dmvnd\.maxLostKeepAlive=150( |$)') 'Managed mvnd gets a larger missed heartbeat budget'
    Start-Sleep 3
    Assert ($first.State -eq 'completed' -and (Alive $first.Daemon)) 'A finished job keeps its Maven daemon past the temporary owner grace period'
    git -C $fixture -c user.name=Soma -c user.email=fixture@example.invalid commit -q --no-gpg-sign --allow-empty -m fixture
    if($LASTEXITCODE -ne 0){throw 'Could not commit Git fixture'}
    $sha=git -C $fixture rev-parse HEAD
    $second=Run 'pass'
    Assert ($second.Branch -eq 'fixture/daemon' -and $second.Head -eq $sha) 'The job identifies the current branch and commit'
    Assert ($second.State -eq 'completed' -and $second.Daemon -eq $first.Daemon) 'The next job reuses the same daemon'
    git -C $fixture switch -q --detach
    $other=Run 'other'
    Assert ($other.Branch -eq 'HEAD detached' -and $other.Head -eq $sha) 'A detached checkout retains its commit'
    Assert ($other.Daemon -ne $first.Daemon) 'A configuration with a different environment gets its own daemon'

    $fail=Run 'fail'
    Assert ($fail.State -eq 'failed' -and (Run 'fail').Daemon -eq $fail.Daemon) 'A failed build keeps the daemon for the next attempt'
    Set-Content (Join-Path $mvn.FullName 'mvnd.properties') 'mvnd.maxLostKeepAlive = 600'
    $serial=Run 'pass' @('--serial') 'test'
    Assert ($serial.State -eq 'completed' -and $serial.Args -notmatch 'mvnd\.maxLostKeepAlive' -and $serial.Args -match 'mvnd\.daemonStorage') 'A registered submodule inherits the reactor heartbeat without losing daemon isolation'
    Assert ($serial.Args -match '(^| )-T 1( |$)') '--serial limits mvnd to one thread'

    $leak=Run 'leak'
    $leaked=[int](Get-Content (Join-Path $fixture 'leak.pid'))
    Assert ($leak.State -eq 'completed' -and (Wait-Until {-not (Alive $leaked) -and -not (Alive $leak.Daemon)})) 'A JVM left behind by a job ends with it, together with the daemon'

    $hang=(Call @('jobs','submit','--path',$fixture,'--config','hang','--kind','build','--','compile')).Value
    Assert (Wait-Until {Test-Path (Join-Path $fixture 'started.txt')}) 'The hanging job started'
    $busy=[int](Get-Content (Join-Path $fixture 'daemon.pid'))
    $null=Call @('jobs','cancel','--job',$hang.job_id)
    $done=(Call @('jobs','wait','--job',$hang.job_id,'--timeout','40','--summary')).Value
    Assert ($done.state -eq 'cancelled' -and (Wait-Until {-not (Alive $busy)})) 'Cancelling a job ends the daemon that was running it'

    $last=Run 'pass'
    Assert (Alive $last.Daemon) 'A new job works after a cancellation'
    $null=Call @('close')
    Assert (Wait-Until {-not (Alive $last.Daemon)}) 'Closing the owner ends every idle daemon'
}finally{$null=Call @('close')}
