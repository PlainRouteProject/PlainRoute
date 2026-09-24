$ErrorActionPreference = 'Stop'

$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$suffix = [guid]::NewGuid().ToString('N').Substring(0, 8)
$backend = "plainroute-native-backend-$suffix"
$testDir = Join-Path $env:TEMP "plainroute-native-$suffix"
$config = Join-Path $testDir 'plainroute.conf'
$stdout = Join-Path $env:TEMP "plainroute-native-$suffix.out.log"
$stderr = Join-Path $env:TEMP "plainroute-native-$suffix.err.log"
$proxyProcess = $null
$backendStarted = $false

try {
    New-Item -ItemType Directory -Path $testDir | Out-Null
    docker run -d --rm --name $backend -p '127.0.0.1::80' nginx:latest | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not start smoke-test backend' }
    $backendStarted = $true
    $upstreamPort = (docker port $backend '80/tcp').Trim().Split(':')[-1]
    if ($LASTEXITCODE -ne 0 -or -not $upstreamPort) { throw 'Could not find backend port' }

    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $listenPort = $listener.LocalEndpoint.Port
    $listener.Stop()

    Set-Content -LiteralPath $config -Value @(
        "listen 127.0.0.1:$listenPort"
        "route example.test / -> http://127.0.0.1:$upstreamPort"
    )

    $binary = Join-Path $project 'target\debug\plainroute.exe'
    if (-not (Test-Path -LiteralPath $binary)) { throw 'Build Plainroute with cargo build first' }
    $proxyProcess = Start-Process -FilePath $binary `
        -WorkingDirectory $testDir -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr

    $url = "http://127.0.0.1:$listenPort/"
    $status = ''
    for ($attempt = 0; $attempt -lt 20; $attempt++) {
        $status = curl.exe --silent --output NUL --write-out '%{http_code}' `
            --header 'Host: example.test' $url
        if ($status -eq '200') { break }
        Start-Sleep -Seconds 1
    }
    if ($status -ne '200') { throw "Expected routed request to return 200, got $status" }

    $status = curl.exe --silent --output NUL --write-out '%{http_code}' `
        --header 'Host: unknown.test' $url
    if ($status -ne '404') { throw "Expected unmatched request to return 404, got $status" }

    Write-Output 'Native smoke test passed: routed request 200, unmatched request 404.'
}
catch {
    if (Test-Path -LiteralPath $stderr) { Get-Content -LiteralPath $stderr -Tail 20 }
    throw
}
finally {
    if ($proxyProcess -and -not $proxyProcess.HasExited) {
        Stop-Process -Id $proxyProcess.Id -Force -ErrorAction SilentlyContinue
    }
    if ($backendStarted) { docker rm -f $backend 2>$null | Out-Null }
    Remove-Item -LiteralPath $config, $stdout, $stderr -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $testDir -ErrorAction SilentlyContinue
}
