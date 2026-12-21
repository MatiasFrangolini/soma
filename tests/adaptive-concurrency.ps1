#requires -Version 7.0
param([Parameter(Mandatory)][string]$BinaryDirectory,[Parameter(Mandatory)][string]$Workspace)
$ErrorActionPreference='Stop'
if (Test-Path -LiteralPath $Workspace) { throw 'Use an empty, new workspace' }
$env:SOMA_HOME=Join-Path $Workspace 'data'
$cli=Join-Path $BinaryDirectory 'soma-cli.exe'
New-Item -ItemType Directory $env:SOMA_HOME | Out-Null
$projects=foreach ($name in 'first','second','third','fourth') {
    $dir=Join-Path $Workspace $name
    New-Item -ItemType Directory $dir | Out-Null
    Set-Content "$dir/pom.xml" '<project><modelVersion>4.0.0</modelVersion><groupId>dev.soma</groupId><artifactId>probe</artifactId><version>1</version></project>'
    Set-Content "$dir/mvnw.cmd" "@echo off`nping -n 60 127.0.0.1 >nul"
    @{id=$name;name=$name;directory=$dir;configs=@();test_configs=@(@{id='tests';name='test';inputs=@('pom.xml','mvnw.cmd')})}
}
@{schema_version=1;job_ram_reserve_mb=0;projects=@($projects)} | ConvertTo-Json -Depth 9 | Set-Content "$env:SOMA_HOME/projects.json"
function Submit-Probe($name,$goal) {
    $result=& $cli jobs submit --path "$Workspace/$name" --kind build -- -T1 $goal | ConvertFrom-Json
    if (!$result.job_id) { throw ($result | ConvertTo-Json) }
    $result.job_id
}
function Wait-Probe($id,$expected) {
    $deadline=[datetime]::UtcNow.AddSeconds(25)
    do {
        $status=& $cli jobs status --job $id | ConvertFrom-Json
        if ($status.job.state -eq $expected -or $status.wait_reason -eq $expected) { return }
        Start-Sleep -Milliseconds 150
    } while ([datetime]::UtcNow -lt $deadline)
    throw "Expected $expected for $id, got $($status.job.state) $($status.wait_reason)"
}
try {
    $first=Submit-Probe first compile
    Wait-Probe $first running
    $same=Submit-Probe first validate
    $others=foreach ($name in 'second','third','fourth') { Submit-Probe $name compile }
    foreach ($id in $others) { Wait-Probe $id running }
    Wait-Probe $same checkout_in_use
    $list=& $cli jobs list | ConvertFrom-Json
    if (@($list.jobs | Where-Object state -eq running).Count -ne 4) { throw 'Missing parallel jobs' }
    Write-Output "PASS 4 concurrent checkouts, worker capacity $($list.concurrency)"
    $null=& $cli jobs cancel --job $first
    Wait-Probe $same running
    Write-Output 'PASS same checkout resumes after cancellation'
} finally {
    $null=& $cli close
}
