$ErrorActionPreference = 'Stop'
function Get-WindowsPackageBinaries {
    param([string]$Root)
    # The controller can build older queued commits; preserve each source's
    # verifier contract instead of rewriting historical package contents.
    if (!(Test-Path (Join-Path $Root 'src/bin/typlo.rs'))) { return @('typlo-rust.exe', 'typlo-settings.exe') }
    $source = Get-Content (Join-Path $Root 'src/windows/update.rs') -Raw
    if ($source.Contains('pub const PACKAGE_BINARIES: [&str; 2]')) { return @('Typlo.exe', 'typlo-settings.exe') }
    return @('Typlo.exe', 'typlo-settings.exe', 'typlo-rust.exe')
}
function Test-WindowsImports {
    param([string[]]$Dlls)
    if (!$Dlls.Count) { throw 'No PE dependencies detected' }
    $system = @('advapi32.dll', 'bcrypt.dll', 'bcryptprimitives.dll', 'combase.dll', 'comdlg32.dll', 'crypt32.dll', 'dwmapi.dll', 'gdi32.dll', 'imm32.dll', 'iphlpapi.dll', 'kernel32.dll', 'ntdll.dll', 'ole32.dll', 'oleaut32.dll', 'opengl32.dll', 'shell32.dll', 'shlwapi.dll', 'user32.dll', 'uxtheme.dll', 'ws2_32.dll')
    foreach ($dll in $Dlls) {
        # Core API sets are virtual Windows contracts, not files in System32.
        if ($dll -notin $system -and $dll -notmatch '^api-ms-win-core-[a-z0-9-]+\.dll$') { throw "Unpackaged runtime dependency: $dll" }
    }
}
function Get-ReleaseVersion {
    param([string]$Root = (Split-Path $PSScriptRoot))
    $manifest = Get-Content (Join-Path $Root 'Cargo.toml') -Raw
    $version = [regex]::Match($manifest, '(?ms)^\[package\]\s*.*?^version\s*=\s*"([^"]+)"').Groups[1].Value
    if ($version -cnotmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') { throw 'Release version must be X.Y.Z' }
    $lock = Get-Content (Join-Path $Root 'Cargo.lock') -Raw
    if ($lock -notmatch ('(?m)^name = "typlo-rust"\r?\nversion = "' + [regex]::Escape($version) + '"')) { throw 'Cargo.lock version mismatch' }
    return $version
}
function Get-ValidatedWindowsAssetNames {
    param($Manifest, [string]$Commit, [string]$Version, [switch]$AllowLegacy)
    if ($manifest.commit -cne $Commit -or $manifest.version -cne $Version) { throw 'Artifact provenance mismatch' }
    $archiveName = 'typlo-win-x64.zip'
    $expected = @($archiveName, "$archiveName.sha256")
    $schema = $manifest.PSObject.Properties['schema_version']
    $platform = $manifest.PSObject.Properties['platform']
    if ($schema -and $platform -and $schema.Value -in @(1, 2) -and $platform.Value -ceq 'windows-x64') {
        if ($schema.Value -eq 2) { $expected += @('typlo-win-x64-setup.exe', 'typlo-win-x64-setup.exe.sha256') }
        # Only this platform has a tested release workflow. Add other platforms
        # with their own build/package gates before accepting their manifests.
    } elseif ($AllowLegacy -and $Version -ceq '0.1.0' -and !$schema -and !$platform) {
        # Keep historical v0.1.0 assets verifiable without changing/deleting them.
        $archiveName = 'typlo-rust-win-x64.zip'
        $expected = @($archiveName, "$archiveName.sha256", 'Typlo-0.1.0-Portable-win-x64.zip')
    } else {
        throw 'Unsupported release manifest schema/platform'
    }
    if (@($manifest.assets).Count -ne $expected.Count) { throw 'Unexpected asset count' }
    foreach ($name in $expected) {
        $entries = @($manifest.assets | Where-Object { $_.name -ceq $name })
        if ($entries.Count -ne 1 -or $entries[0].sha256 -cnotmatch '^[a-f0-9]{64}$') { throw "Invalid asset: $name" }
    }
    return $expected
}
function Read-ReleaseManifest {
    param([string]$Directory, [string]$Commit, [string]$Version, [switch]$AllowLegacy)
    $manifest = Get-Content (Join-Path $Directory 'release-manifest.json') -Raw | ConvertFrom-Json
    $expected = @(Get-ValidatedWindowsAssetNames $manifest $Commit $Version -AllowLegacy:$AllowLegacy)
    $archiveName = $expected[0]
    $schema = $manifest.PSObject.Properties['schema_version']
    foreach ($name in $expected) {
        $entries = @($manifest.assets | Where-Object { $_.name -ceq $name })
        $file = Join-Path $Directory $name
        if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant() -cne $entries[0].sha256) { throw "Asset digest mismatch: $name" }
    }
    $line = (Get-Content (Join-Path $Directory "$archiveName.sha256") -Raw).Trim()
    $digest = ($manifest.assets | Where-Object name -CEQ $archiveName).sha256
    if ($line -cne "$digest  $archiveName") { throw 'Updater checksum mismatch' }
    if ($schema -and $schema.Value -eq 2) {
        $name = 'typlo-win-x64-setup.exe'
        $hash = ($manifest.assets | Where-Object name -CEQ $name).sha256
        if ((Get-Content (Join-Path $Directory "$name.sha256") -Raw).Trim() -cne "$hash  $name") { throw 'Installer checksum mismatch' }
    }
    return $manifest
}
function Test-ReleaseDescriptor {
    param($Manifest, [string]$Commit, [string]$Version)
    if ($Manifest.commit -cne $Commit -or $Manifest.version -cne $Version -or $Manifest.schema_version -notin @(1, 2) -or $Manifest.platform -cne 'windows-x64') { throw 'Release descriptor identity mismatch' }
    $names = @('typlo-win-x64.zip', 'typlo-win-x64.zip.sha256')
    if ($Manifest.schema_version -eq 2) { $names += @('typlo-win-x64-setup.exe', 'typlo-win-x64-setup.exe.sha256') }
    if (@($Manifest.assets).Count -ne $names.Count) { throw 'Unexpected descriptor assets' }
    foreach ($name in $names) {
        $entry = @($Manifest.assets | Where-Object { $_.name -ceq $name })
        if ($entry.Count -ne 1 -or $entry[0].sha256 -cnotmatch '^[a-f0-9]{64}$') { throw 'Invalid descriptor asset/hash' }
    }
}
function Test-UploadedAssets {
    param($Assets, $Manifest, [string]$ManifestDigest, [switch]$AllowMacArchive)
    if ($AllowMacArchive) {
        $macArchive = "typlo-macos-arm64-v$($Manifest.version).tar.gz"
        $Assets = @($Assets | Where-Object { $_.name -cne $macArchive -and $_.name -cne "$macArchive.sha256" })
    }
    $expected = @($Manifest.assets) + @([pscustomobject]@{ name = 'release-manifest.json'; sha256 = $ManifestDigest })
    if (@($Assets).Count -ne $expected.Count) { throw 'Unexpected uploaded asset count' }
    foreach ($file in $expected) {
        $matches = @($Assets | Where-Object { $_.name -ceq $file.name })
        if ($matches.Count -ne 1 -or $matches[0].state -ne 'uploaded' -or $matches[0].digest -cne "sha256:$($file.sha256)") {
            throw "Uploaded asset digest/state mismatch: $($file.name)"
        }
    }
}
