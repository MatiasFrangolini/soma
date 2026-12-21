#requires -Version 7.0
param([Parameter(Mandatory)][string]$BinaryDirectory,[Parameter(Mandatory)][string]$Workspace)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
$cli=Join-Path $BinaryDirectory 'soma-cli.exe'
$data=Join-Path $Workspace 'data'
$env:SOMA_HOME=$data
$fixture=Join-Path $Workspace 'fixture'
New-Item -ItemType Directory -Path $data,$fixture -Force|Out-Null

function Assert([bool]$Condition,[string]$Description){
    if(-not $Condition){throw "FAIL: $Description"}
    Write-Output "PASS: $Description"
}
function Call([string[]]$Arguments){
    $raw=& $cli @Arguments
    $code=$LASTEXITCODE
    try{$value=$raw|ConvertFrom-Json}catch{throw "Invalid CLI JSON ($code): $raw"}
    [pscustomobject]@{Code=$code;Value=$value}
}

Set-Content (Join-Path $fixture 'pom.xml') '<project><modelVersion>4.0.0</modelVersion><groupId>dev.soma</groupId><artifactId>selfreg</artifactId><version>1</version></project>'
@'
@echo off
setlocal EnableDelayedExpansion
set "ARGS=%*"
echo ARGS=%ARGS%>"%~dp0last-args.txt"
pwsh -NoProfile -Command "(Get-Process -Id $PID).PriorityClass.ToString()" >"%~dp0last-priority.txt"
if "%SOMA_TEST_MODE%"=="hang" (
    echo started>"%~dp0started.txt"
    :loop
    ping -n 2 127.0.0.1 >nul
    goto loop
)
if "%SOMA_TEST_MODE%"=="kill_child" (
    echo [INFO] Scanning for projects...
    echo started>"%~dp0started.txt"
    pwsh -NoProfile -Command "$p = Start-Process ping -ArgumentList '-n','30','127.0.0.1' -PassThru; Set-Content '%~dp0child.pid' $p.Id; $p.WaitForExit()"
    rem Simulate mvnw.cmd swallowing negative exit code (-1) and exiting 0!
    exit /b 0
)
if "%SOMA_TEST_MODE%"=="incomplete_maven" (
    echo [INFO] Scanning for projects...
    echo [INFO] --- surefire:3.5.3:test ---
    echo T E S T S
    set "SUFFIX="
    :parse_inc
    if "%~1"=="" goto done_inc
    set "TOK=%~1"
    if "!TOK:~0,28!"=="-Dsurefire.reportNameSuffix=" set "SUFFIX=!TOK:~28!"
    shift
    goto parse_inc
    :done_inc
    if not exist "%~dp0target\surefire-reports" mkdir "%~dp0target\surefire-reports"
    echo ^<testsuite name="Fake" tests="1" failures="0" errors="0" skipped="0" time="0.1"^>^<testcase classname="Fake" name="ok" time="0.1"/^>^</testsuite^>>"%~dp0target\surefire-reports\TEST-Fake-!SUFFIX!.xml"
    exit /b 0
)
if "%SOMA_TEST_MODE%"=="pass_maven" (
    echo [INFO] Scanning for projects...
    echo [INFO] --- surefire:3.5.3:test ---
    set "SUFFIX="
    :parse_pass
    if "%~1"=="" goto done_pass
    set "TOK=%~1"
    if "!TOK:~0,28!"=="-Dsurefire.reportNameSuffix=" set "SUFFIX=!TOK:~28!"
    shift
    goto parse_pass
    :done_pass
    if not exist "%~dp0target\surefire-reports" mkdir "%~dp0target\surefire-reports"
    echo ^<testsuite name="Fake" tests="1" failures="0" errors="0" skipped="0" time="0.1"^>^<testcase classname="Fake" name="ok" time="0.1"/^>^</testsuite^>>"%~dp0target\surefire-reports\TEST-Fake-!SUFFIX!.xml"
    echo [INFO] BUILD SUCCESS
    exit /b 0
)
exit /b 0
'@|Set-Content -LiteralPath (Join-Path $fixture 'mvnw.cmd') -Encoding ascii

$settings=@{
    schema_version=1
    projects=@(@{
        id='selfreg'
        name='Self Regulation Fixture'
        directory=$fixture
        configs=@()
        test_configs=@(
            @{id='tests';name='Parallel tests';env=@{SOMA_TEST_MODE='pass_maven'};inputs=@('pom.xml','mvnw.cmd');parallel_safe=$true;max_forks=4},
            @{id='hang';name='Hang';env=@{SOMA_TEST_MODE='hang'};inputs=@('pom.xml','mvnw.cmd');parallel_safe=$false},
            @{id='kill_child';name='Kill child';env=@{SOMA_TEST_MODE='kill_child'};inputs=@('pom.xml','mvnw.cmd')},
            @{id='incomplete';name='Incomplete Maven';env=@{SOMA_TEST_MODE='incomplete_maven'};inputs=@('pom.xml','mvnw.cmd')}
        )
    })
}
$settings|ConvertTo-Json -Depth 12|Set-Content -LiteralPath (Join-Path $data 'projects.json')

try {
    Assert ((Call @('validate')).Value.ok) 'Config with parallel_safe and max_forks validates'

    # 1. Parallel test config injects -DforkCount=<N> and runs at BelowNormal priority
    $pass=Call @('jobs','submit','--path',$fixture,'--config','tests','--kind','test','--wait','--summary','--','test')
    Assert ($pass.Code -eq 0 -and $pass.Value.verdict -eq 'passed') "Normal Maven test with BUILD SUCCESS passes (got: $($pass.Value | ConvertTo-Json -Compress -Depth 6))"
    Assert ($pass.Value.resource_budget.priority -eq 'below_normal' -and $pass.Value.resource_budget.forks -ge 1 -and $pass.Value.resource_budget.forks -le 4) 'Test job computes resource_budget within max_forks'
    $lastArgs=(Get-Content (Join-Path $fixture 'last-args.txt') -Raw).Trim()
    Assert ($lastArgs -match "-DforkCount=$($pass.Value.resource_budget.forks)") "Maven received auto-calculated -DforkCount=$($pass.Value.resource_budget.forks) ($lastArgs)"
    $lastPrio=(Get-Content (Join-Path $fixture 'last-priority.txt') -Raw).Trim()
    Assert ($lastPrio -eq 'BelowNormal') "Worker process tree runs at BelowNormal priority (observed: $lastPrio)"

    # 2. --serial overrides forkCount to 1
    $serial=Call @('jobs','submit','--path',$fixture,'--config','tests','--kind','test','--serial','--wait','--summary','--','-DforkCount=4','test')
    Assert ($serial.Code -eq 0 -and $serial.Value.resource_budget.serial -eq $true -and $serial.Value.resource_budget.forks -eq 1) '--serial forces forks=1 in resource_budget'
    $serialArgs=(Get-Content (Join-Path $fixture 'last-args.txt') -Raw).Trim()
    Assert ($serialArgs -match '-DforkCount=1' -and $serialArgs -notmatch '-DforkCount=4') "--serial overrides explicit -DforkCount ($serialArgs)"

    # 3. kind=build uses the adaptive thread budget and preserves explicit -T
    $buildAuto=Call @('jobs','submit','--path',$fixture,'--config','tests','--kind','build','--wait','--summary','--','compile')
    $buildAutoArgs=(Get-Content (Join-Path $fixture 'last-args.txt') -Raw).Trim()
    Assert ($buildAuto.Code -eq 0 -and $buildAutoArgs -match "-T $($buildAuto.Value.resource_budget.effective_threads)\b") "Build without -T uses assigned threads ($buildAutoArgs)"
    $buildExplicit=Call @('jobs','submit','--path',$fixture,'--config','tests','--kind','build','--wait','--summary','--','-T2','compile')
    $buildExplicitArgs=(Get-Content (Join-Path $fixture 'last-args.txt') -Raw).Trim()
    Assert ($buildExplicit.Code -eq 0 -and $buildExplicitArgs -match '-T2' -and $buildExplicitArgs -notmatch '-T 1C') "Build preserves explicit -T2 ($buildExplicitArgs)"

    # 4. Bug 2a: Maven exits 0 with partial XML reports but without BUILD SUCCESS -> NEVER passed!
    $inc=Call @('jobs','submit','--path',$fixture,'--config','incomplete','--kind','test','--wait','--summary','--','test')
    Assert ($inc.Code -ne 0 -and $inc.Value.state -eq 'interrupted' -and $inc.Value.verdict -eq 'interrupted') "Maven exiting 0 without BUILD SUCCESS is marked interrupted, not passed (state=$($inc.Value.state), verdict=$($inc.Value.verdict))"

    # 5. Bug 2b: Child process killed externally via Stop-Process while wrapper exits 0 -> NEVER passed!
    Remove-Item (Join-Path $fixture 'child.pid') -ErrorAction SilentlyContinue
    $killed=Call @('jobs','submit','--path',$fixture,'--config','kill_child','--kind','build','--','compile')
    $deadline=[DateTime]::UtcNow.AddSeconds(20)
    while(-not (Test-Path (Join-Path $fixture 'child.pid')) -and [DateTime]::UtcNow -lt $deadline){Start-Sleep -Milliseconds 100}
    $childPid=[int](Get-Content (Join-Path $fixture 'child.pid') -Raw).Trim()
    Stop-Process -Id $childPid -Force
    $killedDone=Call @('jobs','wait','--job',$killed.Value.job_id,'--timeout','30','--summary')
    Assert ($killedDone.Code -ne 0 -and $killedDone.Value.state -eq 'interrupted' -and $killedDone.Value.verdict -eq 'interrupted') "Externally killed child process with wrapper exit 0 is marked interrupted (state=$($killedDone.Value.state))"

    # 6. Bug 1: jobs cancel (single participant -> direct cancel; multi-participant -> requires --force)
    Remove-Item (Join-Path $fixture 'started.txt') -ErrorAction SilentlyContinue
    $one=Call @('jobs','submit','--path',$fixture,'--config','hang','--kind','build','--','compile')
    $deadline=[DateTime]::UtcNow.AddSeconds(20)
    while(-not (Test-Path (Join-Path $fixture 'started.txt')) -and [DateTime]::UtcNow -lt $deadline){Start-Sleep -Milliseconds 100}
    $cancelledOne=Call @('jobs','cancel','--job',$one.Value.job_id)
    Assert ($cancelledOne.Value.ok -and $cancelledOne.Value.cancelled) 'jobs cancel cancels a single-participant job directly'
    $oneDone=Call @('jobs','wait','--job',$one.Value.job_id,'--timeout','30','--summary')
    Assert ($oneDone.Value.state -eq 'cancelled' -and $oneDone.Value.verdict -eq 'cancelled') 'Cancelled job finishes with cancelled verdict'

    Remove-Item (Join-Path $fixture 'started.txt') -ErrorAction SilentlyContinue
    $m1=Call @('jobs','submit','--path',$fixture,'--config','hang','--kind','build','--','compile')
    $m2=Call @('jobs','submit','--path',$fixture,'--config','hang','--kind','build','--','compile')
    Assert ($m1.Value.job_id -eq $m2.Value.job_id) 'Duplicate submit joins same job with 2 participants'
    $reject=Call @('jobs','cancel','--job',$m1.Value.job_id)
    Assert (-not $reject.Value.ok -and $reject.Value.code -eq 'multiple_participants') 'jobs cancel without --force rejects multi-participant job'
    $forced=Call @('jobs','cancel','--job',$m1.Value.job_id,'--force')
    Assert ($forced.Value.ok -and $forced.Value.cancelled -and $forced.Value.forced) 'jobs cancel --force cancels multi-participant job'
    $mDone=Call @('jobs','wait','--job',$m1.Value.job_id,'--timeout','30','--summary')
    Assert ($mDone.Value.state -eq 'cancelled' -and $mDone.Value.verdict -eq 'cancelled') 'Force-cancelled multi-participant job finishes cancelled'
} finally {
    $null=Call @('close')
}
