#requires -Version 7.0
param([Parameter(Mandatory)][string]$BinaryDirectory,[Parameter(Mandatory)][string]$Workspace,[Parameter(Mandatory)][string]$Jdk)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if(Test-Path -LiteralPath $Workspace){throw 'Use a fresh disposable workspace'}
$cli=Join-Path $BinaryDirectory 'soma-cli.exe'
$data=Join-Path $Workspace 'data'
New-Item -ItemType Directory -Path $data -Force|Out-Null
function Invoke-App([string[]]$Arguments) {
    $json=& $cli @Arguments --data-dir $data
    $code=$LASTEXITCODE
    $value=$json|ConvertFrom-Json
    if($null -eq $value -or $value.ok -ne ($code -eq 0)){throw "Invalid CLI result for $Arguments"}
    $value
}
function Assert([bool]$Condition,[string]$Message){
    if(!$Condition){throw "FAIL: $Message"}
    Write-Output "PASS: $Message"
}
function Wait-Closed {
    $until=[DateTime]::UtcNow.AddSeconds(30)
    do {
        if((Invoke-App @('status')).status.state -eq 'closed'){return}
        Start-Sleep -Milliseconds 100
    }while([DateTime]::UtcNow -lt $until)
    throw 'Soma did not close the disposable instance'
}
function Wait-Ready([string]$Operation) {
    $result=Invoke-App @('wait','--operation',$Operation,'--ready','--timeout','40')
    if(!$result.ok){throw ($result|ConvertTo-Json -Depth 6)}
    $result.status
}
function Get-Health([int]$Port) {
    Invoke-RestMethod "http://127.0.0.1:$Port/health" -TimeoutSec 4
}
$listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
$listener.Start()
$port=$listener.LocalEndpoint.Port
$listener.Stop()
& "$Jdk/bin/javac.exe" -J-Xmx64m --release 21 -encoding UTF-8 -d $Workspace "$PSScriptRoot/Probe.java"
if($LASTEXITCODE){throw 'Fixture compilation failed'}
& "$Jdk/bin/jar.exe" --create --file "$Workspace/fixture.jar" --main-class Probe -C $Workspace Probe.class
if($LASTEXITCODE){throw 'Fixture packaging failed'}
$projects=foreach($i in 1..6){
    $dir=(New-Item -ItemType Directory -Path "$Workspace/project $i").FullName
    Copy-Item "$Workspace/fixture.jar" $dir
    if($i -eq 6){
        # Represent the executable Boot JAR layout without a network dependency.
        # This checkout has no port, profile or Actuator URL to guide detection.
        New-Item -ItemType Directory -Path "$Workspace/layout/org/springframework/boot/loader" -Force|Out-Null
        & "$Jdk/bin/jar.exe" --update --file "$dir/fixture.jar" -C "$Workspace/layout" org
        if($LASTEXITCODE){throw 'Boot fixture packaging failed'}
        Set-Content "$dir/.env" "SOMA_MODE=marker-$i"
    }else{
        Set-Content "$dir/.env" @("PORT=$port","SERVER_PORT=$port","SOMA_MODE=marker-$i")
    }
    $config=@{id='compact';name='Compact';jdk=$Jdk;env_file='.env';inputs=@('fixture.jar');
        build=@{executable='cmd.exe';args=@('/d','/c','exit','0')};
        run=@{kind='java_jar';snapshot=$true;artifact='fixture.jar';jvm_args=@('-Xmx48m','-XX:ActiveProcessorCount=2');args=@('managed','0','0')};
        readiness=@{url="http://127.0.0.1:$port/health";json_field='status';timeout_seconds=15}}
    @{id="app-$i";name="App $i";directory=$dir;configs=@($config)}
}
$settings=@{schema_version=1;job_ram_reserve_mb=128;projects=@($projects)}
$settings|ConvertTo-Json -Depth 10|Set-Content "$data/projects.json"
$hash=(Get-FileHash "$data/projects.json").Hash
$envHashes=@(Get-FileHash "$Workspace/project */.env" | ForEach-Object Hash)
$ids=@()
try {
    foreach($i in 1..6){
        $started=Invoke-App @('run','--project',"app-$i")
        if(!$started.ok){throw "Launch $i rejected: $($started.code) $($started.error)"}
        if($i -eq 1){$owner=$started.owner.pid;$null=Wait-Ready $started.operation_id}
        elseif($owner -ne $started.owner.pid){throw 'More than one owner'}
        $ids+=$started.operation_id
    }
    $runs=@(foreach($id in $ids){Wait-Ready $id})
    $all=Invoke-App @('status')
    Assert ($all.active_count -eq 6 -and $all.status.state -eq 'multiple' -and
        @($all.operations|Where-Object readiness -eq 'ready').Count -eq 6 -and
        @($runs.port|Sort-Object -Unique).Count -eq 6 -and $runs[0].port -eq $port) 'One owner serves six ready applications on distinct ports, retaining the first configured port'
    $pids=@(foreach($run in $runs){(Get-Health $run.port).pid})
    Assert (@($pids|Sort-Object -Unique).Count -eq 6) 'The six endpoints belong to six Java processes'
    $until=[DateTime]::UtcNow.AddSeconds(6)
    while($null -eq $all.total_private_working_set_bytes -and [DateTime]::UtcNow -lt $until){
        Start-Sleep -Milliseconds 100
        $all=Invoke-App @('status')
    }
    Assert ($all.total_private_working_set_bytes -gt 0 -and
        $all.total_private_working_set_bytes -eq ($all.operations|Measure-Object private_working_set_bytes -Sum).Sum) 'Memory total counts each application tree exactly once'
    foreach($i in 0..5){
        $logs=Invoke-App @('logs','--operation',$ids[$i])
        $markers=[regex]::Matches($logs.text,'MODE=marker-\d+')
        if($markers.Count -ne 1 -or $markers[0].Value -ne "MODE=marker-$($i+1)" -or
            !$logs.text.Contains("PARENT_PID=$($pids[$i])") -or !$logs.text.Contains("BOUND_PORT=$($runs[$i].port)")){
            throw "Attribution or port mismatch for application $i"
        }
    }
    Assert ($hash -eq (Get-FileHash "$data/projects.json").Hash -and
        !(Compare-Object $envHashes @(Get-FileHash "$Workspace/project */.env" | ForEach-Object Hash))) 'Runtime ports and interleaved logs stay scoped to their operation'
    foreach($command in @(@('stop'),@('restart'),@('status','--health'))){
        Assert ((Invoke-App $command).code -eq 'operation_required') "Ambiguous $command is refused"
    }
    Assert ((Invoke-App @('run','--project','app-1')).code -eq 'busy') 'Another runtime cannot take the same snapshot checkout'
    Assert (!(Invoke-App @('restart','--operation',$ids[1],'--project','app-1')).ok) 'A mismatched restart leaves the original alive'
    Assert ((Invoke-App @('status','--operation',$ids[1],'--health')).health.state -eq 'healthy') 'Health targets the requested process'
    $cursor=(Invoke-App @('logs','--operation',$ids[0],'--tail','0')).cursor
    $null=Get-Health $runs[1].port
    Assert ((Invoke-App @('logs','--operation',$ids[0],'--after',$cursor)).text -eq '') 'A peer request cannot leak into a scoped cursor'
    $restarted=Invoke-App @('restart','--operation',$ids[1])
    $new=Wait-Ready $restarted.operation_id
    Assert ($new.port -eq $runs[1].port -and $new.operation_id -ne $ids[1] -and
        (Get-Health $new.port).pid -ne $pids[1]) 'Restart returns a new ID and retains the assigned port'
    Assert ((Invoke-App @('wait','--operation',$ids[1])).code -eq 'stopped') 'The old result remains available by ID'
    Assert ((Invoke-App @('stop','--operation',$ids[1])).code -eq 'operation_replaced' -and
        (Invoke-App @('status','--operation',$ids[1],'--health')).code -eq 'operation_replaced' -and
        (Invoke-App @('status','--operation',$new.operation_id,'--health')).health.state -eq 'healthy') 'A completed restart rejects controls for the previous ID'
    $finished=Invoke-App @('stop','--operation',$ids[0],'--wait','--timeout','20')
    Assert ($finished.code -eq 'stopped' -and (Invoke-App @('status')).active_count -eq 5 -and
        (Get-Health $runs[5].port).pid -eq $pids[5]) 'Stopping one application preserves the other five'
    $conflict=Invoke-App @('run','--project','app-1','--reuse','--port',[string]$new.port,'--wait-ready','--timeout','20')
    Assert ($conflict.code -eq 'port_busy' -and (Invoke-App @('status')).active_count -eq 5) 'A pinned port conflict fails without taking down its owner'
    $listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,$port)
    $listener.Start()
    $blocked=$listener.LocalEndpoint.Port
    $pinned=Invoke-App @('run','--project','app-1','--port',[string]$blocked,'--reuse','--wait-ready','--timeout','20')
    Assert ($pinned.code -eq 'port_busy') 'A port occupied outside Soma cannot be pinned'
    $auto=Invoke-App @('run','--project','app-1','--reuse','--wait-ready','--timeout','20')
    Assert ($auto.ok -and $auto.status.port -ne $blocked -and (Get-Health $auto.status.port).status -eq 'UP') 'Automatic selection skips a foreign loopback listener'
    $null=Invoke-App @('stop','--operation',$auto.status.operation_id)
    $null=Invoke-App @('wait','--operation',$auto.status.operation_id,'--timeout','20')
    $listener.Stop()
    $reuse=Invoke-App @('run','--project','app-1','--reuse','--wait-ready','--timeout','20')
    Assert ($reuse.ok -and $reuse.status.port -eq $port) 'A freed port can be used again with the original build stamp'
    Assert ((Invoke-App @('stop','--operation',$ids[0])).code -eq 'operation_replaced') 'An obsolete ID cannot stop a replacement'
    $null=Invoke-App @('close')
    Wait-Closed
    $offline=Invoke-App @('logs','--operation',$ids[0],'--after',$cursor)
    Assert ($offline.source -eq 'disk' -and $offline.historical -and !$offline.text.Contains('marker-2') -and
        !(Get-Process -Id $pids -ErrorAction SilentlyContinue) -and
        !(Get-ChildItem "$data/runs" -Recurse -Filter '*.jar')) 'Close drains all owned trees, removes snapshots and preserves scoped history'
} finally {
    $listener.Stop()
    $null=Invoke-App @('close')
    Wait-Closed
}
