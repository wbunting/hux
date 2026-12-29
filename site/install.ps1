$ErrorActionPreference = 'Stop'
$arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()) {
    'X64' { 'x86_64' }
    'Arm64' { 'aarch64' }
    default { throw 'Hux requires x64 or ARM64 Windows.' }
}
$name = "hux-$arch-pc-windows-msvc.zip"
$base = 'https://github.com/wbunting/hux/releases/latest/download'
$tmp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$dest = Join-Path $env:LOCALAPPDATA 'Hux\bin'
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    Invoke-WebRequest -UseBasicParsing "$base/$name" -OutFile "$tmp\$name"
    Invoke-WebRequest -UseBasicParsing "$base/$name.sha256" -OutFile "$tmp\checksum"
    $expected = ((Get-Content "$tmp\checksum" -Raw) -split '\s+')[0]
    if ((Get-FileHash "$tmp\$name" -Algorithm SHA256).Hash -ne $expected) { throw 'Hux checksum mismatch.' }
    Expand-Archive "$tmp\$name" -DestinationPath "$tmp\build"
    & "$tmp\build\hux.exe" --version
    if ($LASTEXITCODE -ne 0) { throw 'Hux binary failed to start.' }
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    Copy-Item "$tmp\build\hux.exe" "$dest\hux.exe" -Force
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($userPath -split ';') -notcontains $dest) {
        [Environment]::SetEnvironmentVariable('Path', "$dest;$userPath", 'User')
    }
    if (($env:Path -split ';') -notcontains $dest) { $env:Path = "$dest;$env:Path" }
    Write-Host "Installed $dest\hux.exe"
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force
}
