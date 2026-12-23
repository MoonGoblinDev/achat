# Installs or updates achat for the current user.
$ErrorActionPreference = 'Stop'
& {
    $repo = 'https://github.com/MoonGoblinDev/achat'
    $file = 'achat-x86_64-pc-windows-msvc.zip'
    $bin = if ($env:ACHAT_BIN) { $env:ACHAT_BIN } else { Join-Path $env:LOCALAPPDATA 'Programs\achat' }
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        $ProgressPreference = 'SilentlyContinue'
        Write-Host "Downloading $file"
        Invoke-WebRequest -UseBasicParsing "$repo/releases/latest/download/$file" -OutFile "$tmp\$file"
        Invoke-WebRequest -UseBasicParsing "$repo/releases/latest/download/SHA256SUMS" -OutFile "$tmp\SHA256SUMS"
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match "\s$([regex]::Escape($file))$" }
        $got = (Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash
        if (-not $line -or ($line -split '\s+')[0] -ne $got) { throw 'achat: the download is damaged (SHA-256 does not match)' }
        Expand-Archive "$tmp\$file" $tmp

        New-Item -ItemType Directory -Force $bin | Out-Null
        $exe = Join-Path $bin 'achat.exe'
        # A running program cannot be replaced on Windows.
        $running = (Test-Path $exe) -and ((& $exe status) -match 'running')
        if ($running) { & $exe down }
        Move-Item -Force "$tmp\achat.exe" $exe
        if ($running) { & $exe up }

        $path = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (($path -split ';') -notcontains $bin) {
            [Environment]::SetEnvironmentVariable('Path', "$path;$bin".TrimStart(';'), 'User')
            Write-Host 'Added to your PATH; open a new terminal to use it.'
        }
        $env:Path += ";$bin"
        Write-Host "Installed $(& $exe --version) in $bin"
    } finally {
        Remove-Item -Recurse -Force $tmp
    }
}
