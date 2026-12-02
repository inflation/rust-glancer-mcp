$ErrorActionPreference = 'Stop'
$dest = if ($env:RUST_GLANCER_INSTALL_DIR) { $env:RUST_GLANCER_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'rust-glancer-mcp' }
$bin = if ($env:RUST_GLANCER_BIN_DIR) { $env:RUST_GLANCER_BIN_DIR } else { $dest }
$tmp = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid())
New-Item -Type Directory -Force $dest, $bin, $tmp | Out-Null
$dest = (Resolve-Path -LiteralPath $dest).ProviderPath
$bin = (Resolve-Path -LiteralPath $bin).ProviderPath
try {
    $archive = Join-Path $tmp 'engine.tar.gz'
    Invoke-WebRequest 'https://codeload.github.com/rust-glancer/rust-glancer/tar.gz/refs/tags/v0.5.2' -OutFile $archive
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne 'f54bfc2b7777edf80cdf363c9f40051419192a58b73a079adfaed34f313c7eec') { throw 'Engine checksum mismatch' }
    $source = New-Item -Type Directory (Join-Path $tmp 'engine')
    tar -xf $archive -C $source.FullName --strip-components=1 --exclude "*/editors/zed/LICENSE-*"
    if ($LASTEXITCODE -ne 0) { throw 'Invalid engine archive' }
    $target = "x86_64-pc-windows-msvc"
    Push-Location $source.FullName
    try {
        git apply -- "$PSScriptRoot/rust-language-id.patch"
        if ($LASTEXITCODE -ne 0) { throw 'Engine compatibility patch failed' }
        cargo +stable build --target $target --locked --profile dist -p rust-glancer --target-dir "$tmp/target"
        if ($LASTEXITCODE -ne 0) { throw 'Engine build failed' }
    } finally { Pop-Location }
    $builtEngine = "$tmp/target/$target/dist/rust-glancer.exe"
    if ((& $builtEngine --version) -ne 'rust-glancer 0.5.2') { throw 'Unexpected engine version' }
    rustup component add rust-src
    if ($LASTEXITCODE -ne 0) { throw 'rust-src installation failed' }
    cargo build --target $target --locked --release --manifest-path "$PSScriptRoot/../Cargo.toml" --target-dir "$tmp/target"
    if ($LASTEXITCODE -ne 0) { throw 'Bridge build failed' }
    $bridge = "$tmp/target/$target/release/rust-glancer-mcp.exe"
    & $bridge --help | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Invalid bridge executable' }
    $bridgeHash = (Get-FileHash $bridge).Hash
    $engineHash = (Get-FileHash $builtEngine).Hash
    $releaseKey = $bridgeHash + "-" + $engineHash
    $release = Join-Path $dest ("versions/" + $releaseKey)
    $previousPointer = Join-Path $dest 'previous-release.path'
    $createdRelease = $false
    $pointer = Join-Path $dest 'rust-glancer-active.path'
    $encoding = New-Object System.Text.UTF8Encoding($false)
    $changes = New-Object System.Collections.ArrayList
    # Serialize publication, including legacy launcher migration.
    $lock = [IO.File]::Open((Join-Path $dest 'install.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
    function Publish-File($source, $path) {
        $stage = "$path.$([guid]::NewGuid()).tmp"
        $backup = $null
        try {
            [IO.File]::Copy($source, $stage)
            if ([IO.File]::Exists($path)) {
                $backup = "$path.$([guid]::NewGuid()).bak"
                [IO.File]::Replace($stage, $path, $backup)
            } else {
                [IO.File]::Move($stage, $path)
            }
            [void]$changes.Add(@{Path=$path; Backup=$backup})
        } finally { if ([IO.File]::Exists($stage)) { [IO.File]::Delete($stage) } }
    }
    $published = $false
    try {
        $active = Join-Path $release 'rust-glancer-mcp.exe'
        $leasePath = Join-Path $release '.lease'
        if (![IO.Directory]::Exists($release)) {
            $versions = [IO.Directory]::CreateDirectory((Split-Path -Parent $release))
            $stage = Join-Path $versions.FullName ([guid]::NewGuid().ToString('N'))
            [IO.Directory]::CreateDirectory($stage) | Out-Null
            try {
                [IO.File]::Copy($bridge, (Join-Path $stage 'rust-glancer-mcp.exe'))
                [IO.File]::Copy($builtEngine, (Join-Path $stage 'rust-glancer.exe'))
                [IO.File]::WriteAllText((Join-Path $stage '.lease'), '')
                [IO.Directory]::Move($stage, $release)
                $createdRelease = $true
            } finally {
                if ([IO.Directory]::Exists($stage)) { [IO.Directory]::Delete($stage, $true) }
            }
        } else {
            # An interrupted installation from an older installer can leave a
            # partial release. Replace only missing or mismatched artifacts.
            $releaseEngine = Join-Path $release 'rust-glancer.exe'
            if (![IO.File]::Exists($active) -or (Get-FileHash -LiteralPath $active).Hash -ne $bridgeHash) {
                Publish-File $bridge $active
            }
            if (![IO.File]::Exists($releaseEngine) -or (Get-FileHash -LiteralPath $releaseEngine).Hash -ne $engineHash) {
                Publish-File $builtEngine $releaseEngine
            }
            if (![IO.File]::Exists($leasePath)) { [IO.File]::WriteAllText($leasePath, '') }
        }
        $wasActive = $null
        if ([IO.File]::Exists($pointer)) {
            $wasActive = [IO.File]::ReadAllText($pointer)
            if ($wasActive -ne $active) {
                [IO.File]::WriteAllText("$tmp/previous", (Split-Path -Parent $wasActive), $encoding)
                Publish-File "$tmp/previous" $previousPointer
            }
        }
        [IO.File]::WriteAllText("$tmp/location", $pointer, $encoding)
        [IO.File]::WriteAllText("$tmp/active", $active, $encoding)

        # Replace launchers that would keep the host in the client's job.
        # After this migration, later upgrades can switch only the pointer.
        foreach ($dir in (@($bin, $dest) | Select-Object -Unique)) {
            $location = Join-Path $dir 'rust-glancer-mcp-launcher-v2.location'
            $configured = [IO.File]::Exists($location)
            $entries = @('rust-glancer-mcp.exe')
            if ($dir -eq $bin) { $entries += 'rust-glancer-query.exe' }
            foreach ($entry in ($entries | Select-Object -Unique)) {
                $path = Join-Path $dir $entry
                if (!$configured -or ![IO.File]::Exists($path)) { Publish-File $bridge $path }
            }
            if (!$configured -or [IO.File]::ReadAllText($location) -ne $pointer) {
                Publish-File "$tmp/location" $location
            }
        }
        $engine = Join-Path $dest 'rust-glancer.exe'
        if (![IO.File]::Exists($engine) -or (Get-FileHash $engine).Hash -ne (Get-FileHash "$release/rust-glancer.exe").Hash) {
            Publish-File "$release/rust-glancer.exe" $engine
        }
        if ($wasActive -ne $active) { Publish-File "$tmp/active" $pointer }
        $published = $true
    } catch {
        for ($i=$changes.Count-1; $i -ge 0; $i--) {
            $change = $changes[$i]
            if ($change.Backup) { [IO.File]::Replace($change.Backup, $change.Path, [System.Management.Automation.Language.NullString]::Value) }
            else { [IO.File]::Delete($change.Path) }
        }
        if ($createdRelease) { Remove-Item -LiteralPath $release -Recurse -Force -ErrorAction SilentlyContinue }
        throw
    } finally {
        try {
            if ($published) {
                $previous = if ([IO.File]::Exists($previousPointer)) { [IO.File]::ReadAllText($previousPointer) }
                foreach ($dir in Get-ChildItem -Directory -LiteralPath (Join-Path $dest 'versions')) {
                    if (($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $dir.Name -notmatch '^[A-F0-9]{64}-[A-F0-9]{64}$' -or $dir.FullName -eq $release -or $dir.FullName -eq $previous) { continue }
                    try {
                        $lease = [IO.File]::Open((Join-Path $dir.FullName '.lease'), 'Open', 'ReadWrite', 'Delete')
                        try { Remove-Item -LiteralPath $dir.FullName -Recurse -Force } finally { $lease.Dispose() }
                    } catch [IO.IOException] { continue }
                }
            }
        } catch { Write-Warning "Release activated. Cleanup deferred: $_" } finally { $lock.Dispose() }
    }
    foreach ($change in $changes) { if ($change.Backup) { [IO.File]::Delete($change.Backup) } }
    $legacyLocation = Join-Path $dest 'rust-glancer-launcher.location'
    $legacy = Join-Path $dest 'rust-glancer-bridge.exe'
    if ([IO.File]::Exists($legacyLocation) -and [IO.File]::ReadAllText($legacyLocation) -eq $pointer -and [IO.File]::Exists($legacy)) {
        Remove-Item -LiteralPath $legacy -ErrorAction Continue
    }
    Write-Output "Installed rust-glancer-mcp and rust-glancer-query in $bin"
} finally { Remove-Item -Recurse -Force $tmp }
