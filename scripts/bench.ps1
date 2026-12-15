<#
.SYNOPSIS
  Runs the Criterion benchmarks (P2-01) and compares them with the stored baseline.

.DESCRIPTION
  Builds and runs the parse, xtream, db, search and tails benches (feature perf-fixtures: the database key is a
  throwaway one, the Credential Manager is never used). Collects each benchmark's median and:
    - writes src-tauri\benches\bench-baseline.json if there is none (or with -UpdateBaseline);
    - otherwise compares, and exits 1 if any benchmark is more than -Threshold slower (15%) and
      at least -MinDeltaMs slower in absolute terms (0.05 ms: sub-millisecond benchmarks swing
      by more than 15% between runs).
  Every run also writes src-tauri\target\bench-latest.json.

  Medians are machine-specific: the comparison runs only on the machine that recorded the
  baseline (its "rig" line); elsewhere (a CI runner, say) the results are recorded in
  bench-latest.json and not compared, unless -CompareAnyRig. The first run straight
  after a compile was up to 29% slower than later runs on the reference rig, so record a
  baseline from a warm run (run the script twice, then -UpdateBaseline).

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\bench.ps1
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\bench.ps1 -UpdateBaseline
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\bench.ps1 -Bench search
#>
param(
    [switch]$UpdateBaseline,
    [double]$Threshold = 0.15,
    [double]$MinDeltaMs = 0.05,
    [string[]]$Bench = @('parse', 'xtream', 'db', 'search', 'tails'),
    [switch]$CompareAnyRig
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$crate = Join-Path $repo 'src-tauri'
$baselinePath = Join-Path $crate 'benches\bench-baseline.json'
$latestPath = Join-Path $crate 'target\bench-latest.json'
$criterionDir = Join-Path $crate 'target\criterion'

$started = Get-Date
$clock = [Diagnostics.Stopwatch]::StartNew()
$env:ECHOSTREAM_EPHEMERAL_DB_KEY = '1'

Push-Location $crate
try {
    $benchArgs = @('bench', '--features', 'perf-fixtures')
    foreach ($b in $Bench) { $benchArgs += @('--bench', $b) }
    $benchArgs += @('--', '--noplot')
    Write-Host "cargo $($benchArgs -join ' ')"
    & cargo @benchArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo bench failed (exit $LASTEXITCODE)" }
}
finally {
    Pop-Location
}

# Each benchmark of this run left <id>\new\benchmark.json and estimates.json.
$results = [ordered]@{}
Get-ChildItem -Path $criterionDir -Recurse -Filter 'estimates.json' |
    Where-Object { $_.Directory.Name -eq 'new' -and $_.LastWriteTime -ge $started } |
    Sort-Object FullName |
    ForEach-Object {
        $meta = Get-Content -Raw -Path (Join-Path $_.DirectoryName 'benchmark.json') | ConvertFrom-Json
        $est = Get-Content -Raw -Path $_.FullName | ConvertFrom-Json
        $results[$meta.full_id] = [math]::Round($est.median.point_estimate / 1e6, 4)
    }
# The tails bench (p50/p95/p99 under load) writes its own file.
$tailsPath = Join-Path $crate 'target\bench-tails.json'
if ((Test-Path $tailsPath) -and (Get-Item $tailsPath).LastWriteTime -ge $started) {
    (Get-Content -Raw -Path $tailsPath | ConvertFrom-Json).PSObject.Properties | Sort-Object Name | ForEach-Object { $results[$_.Name] = [double]$_.Value }
}
if ($results.Count -eq 0) { throw "no benchmark results found under $criterionDir" }

$cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1)
$ramGb = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB)
$rig = "$($cpu.Name.Trim()), $($cpu.NumberOfCores) cores / $($cpu.NumberOfLogicalProcessors) threads, $ramGb GB RAM, $((Get-CimInstance Win32_OperatingSystem).Caption)"
$elapsed = [math]::Round($clock.Elapsed.TotalSeconds)
$doc = [ordered]@{
    created = (Get-Date).ToString('s')
    rig = $rig
    unit = 'milliseconds, Criterion median'
    profile = 'bench (opt-level 3, no LTO, 16 codegen units)'
    runSeconds = $elapsed
    results = $results
}
New-Item -ItemType Directory -Force -Path (Split-Path $latestPath) | Out-Null
$doc | ConvertTo-Json -Depth 4 | Out-File -Encoding utf8 -FilePath $latestPath

if ($UpdateBaseline -or -not (Test-Path $baselinePath)) {
    $doc | ConvertTo-Json -Depth 4 | Out-File -Encoding utf8 -FilePath $baselinePath
    Write-Host "Baseline written: $baselinePath ($($results.Count) benchmarks, $elapsed s)"
    $results.GetEnumerator() | ForEach-Object { '{0,-52} {1,12:N3} ms' -f $_.Key, $_.Value } | Write-Host
    exit 0
}

$baseDoc = Get-Content -Raw -Path $baselinePath | ConvertFrom-Json
if ($baseDoc.rig -ne $rig -and -not $CompareAnyRig) {
    Write-Host "The baseline was recorded on another machine ($($baseDoc.rig)); this one is $rig."
    Write-Host "Results recorded in $latestPath, not compared ($($results.Count) benchmarks, $elapsed s)."
    $results.GetEnumerator() | ForEach-Object { '{0,-52} {1,12:N3} ms' -f $_.Key, $_.Value } | Write-Host
    exit 0
}
$base = $baseDoc.results
$baseMap = @{}
$base.PSObject.Properties | ForEach-Object { $baseMap[$_.Name] = [double]$_.Value }
$regressions = 0
Write-Host ('{0,-52} {1,12} {2,12} {3,9}' -f 'benchmark', 'baseline ms', 'now ms', 'change')
foreach ($k in $results.Keys) {
    $now = [double]$results[$k]
    if (-not $baseMap.ContainsKey($k)) {
        Write-Host ('{0,-52} {1,12} {2,12:N3} {3,9}' -f $k, '-', $now, 'new')
        continue
    }
    $was = $baseMap[$k]
    $change = if ($was -gt 0) { ($now - $was) / $was } else { 0 }
    $flag = ''
    if ($change -gt $Threshold -and ($now - $was) -ge $MinDeltaMs) { $flag = '  REGRESSION'; $regressions++ }
    elseif ($change -gt $Threshold) { $flag = '  (under the absolute floor)' }
    Write-Host ('{0,-52} {1,12:N3} {2,12:N3} {3,8:P0}{4}' -f $k, $was, $now, $change, $flag)
}
Write-Host "Run took $elapsed s."
if ($regressions -gt 0) {
    Write-Host "$regressions benchmark(s) more than $([math]::Round($Threshold * 100))% slower than the baseline."
    exit 1
}
Write-Host "No regression above $([math]::Round($Threshold * 100))%."
exit 0
