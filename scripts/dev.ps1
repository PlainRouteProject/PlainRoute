param(
    [Parameter(Position = 0)]
    [ValidateSet('build', 'test', 'check', 'run', 'fmt', 'smoke')]
    [string]$Task = 'test'
)

$ErrorActionPreference = 'Stop'
$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path

docker build --quiet -f (Join-Path $project 'Dockerfile.dev') -t plainroute-dev $project | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Could not build the Rust development image' }

if ($Task -eq 'smoke') {
    & (Join-Path $PSScriptRoot 'smoke.ps1')
    return
}

$dockerArgs = @(
    'run', '--rm',
    '-v', "${project}:/work",
    '-v', 'plainroute-cargo:/usr/local/cargo/registry',
    '-v', 'plainroute-target:/build/target',
    '-e', 'CARGO_TARGET_DIR=/build/target',
    '-w', '/work'
)
if ($Task -eq 'run') {
    $dockerArgs += @('-p', '127.0.0.1:8080:8080')
}
$dockerArgs += @('plainroute-dev', 'cargo')

switch ($Task) {
    'build' { $dockerArgs += @('build', '--locked') }
    'test'  { $dockerArgs += @('test', '--locked') }
    'check' { $dockerArgs += @('run', '--locked', '--', 'check', 'plainroute.docker.conf') }
    'run'   { $dockerArgs += @('run', '--locked', '--', 'run', 'plainroute.docker.conf') }
    'fmt'   { $dockerArgs += @('fmt', '--check') }
}

& docker @dockerArgs
if ($LASTEXITCODE -ne 0) { throw "Plainroute $Task failed" }
