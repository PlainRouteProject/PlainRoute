$ErrorActionPreference = 'Stop'

$project = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$suffix = [guid]::NewGuid().ToString('N').Substring(0, 8)
$network = "plainroute-smoke-$suffix"
$backend = "plainroute-backend-$suffix"
$proxy = "plainroute-proxy-$suffix"
$config = Join-Path $project '.smoke.conf'
$networkCreated = $false

try {
    Set-Content -LiteralPath $config -Value @(
        'listen 0.0.0.0:8080'
        "route example.test / -> http://${backend}:80"
    )

    docker network create $network | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not create smoke-test network' }
    $networkCreated = $true

    docker run -d --name $backend --network $network nginx:latest | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not start smoke-test backend' }

    docker run -d --name $proxy --network $network -p '127.0.0.1::8080' `
        -v "${project}:/work" -v 'plainroute-cargo:/usr/local/cargo/registry' `
        -v 'plainroute-target:/build/target' -e 'CARGO_TARGET_DIR=/build/target' `
        -w /work plainroute-dev cargo run --locked -- run .smoke.conf | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not start Plainroute' }

    $publishedPort = (docker port $proxy '8080/tcp').Trim().Split(':')[-1]
    if ($LASTEXITCODE -ne 0 -or -not $publishedPort) { throw 'Could not find Plainroute port' }
    $url = "http://127.0.0.1:$publishedPort/"

    $status = ''
    for ($attempt = 0; $attempt -lt 30; $attempt++) {
        $status = curl.exe --silent --output NUL --write-out '%{http_code}' `
            --header 'Host: example.test' $url
        if ($status -eq '200') { break }
        Start-Sleep -Seconds 1
    }
    if ($status -ne '200') { throw "Expected routed request to return 200, got $status" }

    $status = curl.exe --silent --output NUL --write-out '%{http_code}' `
        --header 'Host: unknown.test' $url
    if ($status -ne '404') { throw "Expected unmatched request to return 404, got $status" }

    Write-Output 'Smoke test passed: routed request 200, unmatched request 404.'
}
catch {
    docker logs $proxy 2>$null
    throw
}
finally {
    docker rm -f $proxy $backend 2>$null | Out-Null
    if ($networkCreated) { docker network rm $network 2>$null | Out-Null }
    Remove-Item -LiteralPath $config -ErrorAction SilentlyContinue
}
