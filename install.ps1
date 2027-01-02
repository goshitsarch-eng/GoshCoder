# Run in a child scope even when invoked via irm | iex.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    if ($env:OS -ne 'Windows_NT' -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
        throw 'Use x64 PowerShell on Windows x64.'
    }

    $version = '0.1.1-dev'
    $name = "goshcoder-$version-windows-amd64"
    $expected = '121ddc63fc138cde933f28e87866f38a9a799624acbdab56c1151b281bcba425'
    $url = "https://github.com/goshitsarch-eng/GoshCoder/releases/download/v$version/$name.zip"
    $base = Join-Path $env:LOCALAPPDATA 'Programs/GoshCoder'
    $dest = Join-Path $base $version
    $app = Join-Path $dest 'goshcoder.exe'
    $temp = Join-Path $base ([guid]::NewGuid().ToString())
    [void][IO.Directory]::CreateDirectory($temp)
    try {
        Write-Host "Downloading $name"
        $archive = Join-Path $temp 'package.zip'
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $expected) {
            throw 'Archive SHA-256 mismatch.'
        }
        Expand-Archive -LiteralPath $archive -DestinationPath $temp
        $source = Join-Path $temp $name
        $exe = Join-Path $source 'goshcoder.exe'
        if (Test-Path -LiteralPath $dest) {
            if ((Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath $app).Hash) {
                throw "Existing installation differs at $dest. Move it aside before retrying."
            }
        } else {
            [IO.Directory]::Move($source, $dest)
        }
        $result = & $app version
        if ($LASTEXITCODE -ne 0 -or $result -ne "GoshCoder $version") {
            throw "Could not verify $app."
        }
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if ($dest -notin ($userPath -split ';')) {
            [Environment]::SetEnvironmentVariable('Path', ("$dest;$userPath").TrimEnd(';'), 'User')
        }
        if ($dest -notin ($env:Path -split ';')) {
            $env:Path = "$dest;$env:Path"
        }
        Write-Host "$result installed at $app"
    } finally {
        Remove-Item -LiteralPath $temp -Recurse -Force
    }
}
