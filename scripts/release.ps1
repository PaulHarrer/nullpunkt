<#
.SYNOPSIS
Builds, signs and publishes a Nullpunkt release with the in-app self-updater feed.

.DESCRIPTION
Given -Version x.y.z this script:
  1. verifies the git working tree is clean;
  2. bumps [workspace.package] version in Cargo.toml and the Windows version
     resource in crates/app/assets/nullpunkt.rc;
  3. requires NULLPUNKT_UPDATE_PUBKEY (compile-time Ed25519 public key baked
     into nullpunkt.exe) and NULLPUNKT_UPDATE_SEED (base64 Ed25519 signing seed,
     never stored in the repo);
  4. runs `rune bundle` for win-dir, win-zip and win-setup, with rustc path
     remapping (scripts/build-paths.ps1) so local paths stay out of the
     binaries;
  5. builds and signs `latest.json` from `target/bundle/nullpunkt.bundle.json`
     with `rune-update-sign manifest --from-bundle ...` using a monotonic
     sequence derived from the version: major*1_000_000 + minor*1_000 + patch
     (e.g. 0.2.0 -> 2000, 0.2.1 -> 2001, 1.0.0 -> 1_000_000);
  6. scans the win-dir nullpunkt.exe, the win-setup exe and latest.json, and
     stops if any of them contains the user profile, cargo home, rustup home or
     repository path;
  7. commits the version bump (skipped when the version is already current),
     tags v<ver>, pushes the commit and tag, and creates the GitHub release
     with latest.json, the win-zip and the win-setup exe uploaded.

-DryRun validates arguments, prints every step and changes nothing (no files
written, no commits, no pushes, no uploads). Missing environment variables or
tools are reported as warnings instead of failing the dry run.

One-time key setup is documented in README.md ("Updates"); never commit the
signing seed.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'build-paths.ps1')

$RepoRoot = Split-Path -Parent $PSScriptRoot
$GithubOwner = 'PaulHarrer'
$GithubRepo = 'nullpunkt'
$DownloadBase = "https://github.com/$GithubOwner/$GithubRepo/releases/download/v$Version"

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Invoke-External {
    param(
        [Parameter(Mandatory = $true)][string]$Program,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [Parameter(Mandatory = $true)][string]$Description
    )
    $display = "$Program $($Arguments -join ' ')"
    if ($DryRun) {
        Write-Host "[dry-run] $Description"
        Write-Host "          $display"
        return
    }
    Write-Host "$Description"
    Write-Host "  $display"
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Description failed (exit code $LASTEXITCODE): $display"
    }
}

function Write-TextFilePreservingCrlf([string]$Path, [string]$Text) {
    $encoding = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Text, $encoding)
}

function Get-RequiredCommand([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if (-not $cmd) {
        if ($DryRun) {
            Write-Host "[dry-run] warning: '$Name' is not on PATH; a real release requires it" -ForegroundColor Yellow
            return $null
        }
        throw "'$Name' is not on PATH; a real release requires it"
    }
    return $cmd.Source
}

try {
    if ($Version -notmatch '^(\d+)\.(\d+)\.(\d+)$') {
        throw "Version must be x.y.z (for example 0.2.0), got '$Version'"
    }
    $major = [int64]$Matches[1]
    $minor = [int64]$Matches[2]
    $patch = [int64]$Matches[3]
    if ($minor -ge 1000 -or $patch -ge 1000) {
        throw "minor and patch must be < 1000 so the derived sequence stays monotonic"
    }
    # Deterministic monotonic sequence for the updater manifest anti-rollback check.
    $sequence = $major * 1000000 + $minor * 1000 + $patch
    $tag = "v$Version"

    Push-Location $RepoRoot
    try {
        Write-Step "Repository root: $RepoRoot (release $tag, sequence $sequence)"

        # 1. Clean working tree -------------------------------------------------
        Write-Step "Checking that the git working tree is clean"
        $status = & git status --porcelain
        if ($LASTEXITCODE -ne 0) {
            throw "git status failed"
        }
        if ($status) {
            $message = "the git working tree is not clean:`n$status"
            if ($DryRun) {
                Write-Host "[dry-run] warning: $message" -ForegroundColor Yellow
            } else {
                throw $message
            }
        } else {
            Write-Host "Working tree is clean."
        }

        # 2. Environment requirements ------------------------------------------
        Write-Step "Checking release environment"
        if ([string]::IsNullOrWhiteSpace($env:NULLPUNKT_UPDATE_PUBKEY)) {
            $msg = "NULLPUNKT_UPDATE_PUBKEY (base64 Ed25519 public key) must be set; the release build embeds it as the updater trust root"
            if ($DryRun) {
                Write-Host "[dry-run] warning: $msg" -ForegroundColor Yellow
            } else {
                throw $msg
            }
        } else {
            Write-Host "NULLPUNKT_UPDATE_PUBKEY is set."
        }
        if ([string]::IsNullOrWhiteSpace($env:NULLPUNKT_UPDATE_SEED)) {
            $msg = "NULLPUNKT_UPDATE_SEED (base64 Ed25519 signing seed) must be set to sign latest.json; keep it in a user env var or CI secret, never in the repo"
            if ($DryRun) {
                Write-Host "[dry-run] warning: $msg" -ForegroundColor Yellow
            } else {
                throw $msg
            }
        } else {
            Write-Host "NULLPUNKT_UPDATE_SEED is set."
        }
        $rune = Get-RequiredCommand 'rune'
        $signTool = Get-RequiredCommand 'rune-update-sign'
        $gh = Get-RequiredCommand 'gh'
        if (-not $DryRun) {
            & git rev-parse --abbrev-ref HEAD | Out-Null
        }

        # 3. Bump versions ------------------------------------------------------
        Write-Step "Bumping workspace version to $Version"
        $cargoToml = Join-Path $RepoRoot 'Cargo.toml'
        $cargoText = [System.IO.File]::ReadAllText($cargoToml)
        $versionPattern = '(?s)(\[workspace\.package\].*?\nversion\s*=\s*")([^"]*)(")'
        $versionMatch = [regex]::Match($cargoText, $versionPattern)
        if (-not $versionMatch.Success) {
            throw "could not find [workspace.package] version in $cargoToml"
        }
        $oldCargoVersion = $versionMatch.Groups[2].Value
        $newCargoText = [regex]::Replace($cargoText, $versionPattern, "`${1}$Version`${3}")
        if ($oldCargoVersion -eq $Version) {
            Write-Host "  Cargo.toml [workspace.package] version is already $Version"
        } else {
            Write-Host "  Cargo.toml [workspace.package] version: $oldCargoVersion -> $Version"
        }

        $rcPath = Join-Path $RepoRoot 'crates\app\assets\nullpunkt.rc'
        $rcText = [System.IO.File]::ReadAllText($rcPath)
        $rcFields = @(
            @{ Name = 'FILEVERSION'; Pattern = '(?m)^(\s*FILEVERSION\s+)\d+,\d+,\d+,\d+' },
            @{ Name = 'PRODUCTVERSION'; Pattern = '(?m)^(\s*PRODUCTVERSION\s+)\d+,\d+,\d+,\d+' },
            @{ Name = 'FileVersion'; Pattern = '(?m)^(\s*VALUE\s+"FileVersion",\s+")[^"]*(")' },
            @{ Name = 'ProductVersion'; Pattern = '(?m)^(\s*VALUE\s+"ProductVersion",\s+")[^"]*(")' }
        )
        foreach ($field in $rcFields) {
            if (-not [regex]::IsMatch($rcText, $field.Pattern)) {
                throw "nullpunkt.rc did not contain the expected version fields"
            }
        }
        $newRcText = $rcText
        $newRcText = [regex]::Replace($newRcText, $rcFields[0].Pattern, "`${1}$major,$minor,$patch,0")
        $newRcText = [regex]::Replace($newRcText, $rcFields[1].Pattern, "`${1}$major,$minor,$patch,0")
        $newRcText = [regex]::Replace($newRcText, $rcFields[2].Pattern, "`${1}$Version`${2}")
        $newRcText = [regex]::Replace($newRcText, $rcFields[3].Pattern, "`${1}$Version`${2}")
        if ($newRcText -eq $rcText) {
            Write-Host "  nullpunkt.rc version fields are already $Version"
        } else {
            Write-Host "  nullpunkt.rc FILEVERSION/PRODUCTVERSION/FileVersion/ProductVersion -> $major,$minor,$patch,0 / $Version"
        }

        if ($DryRun) {
            Write-Host "[dry-run] would write the updated Cargo.toml and nullpunkt.rc"
        } else {
            Write-TextFilePreservingCrlf $cargoToml $newCargoText
            Write-TextFilePreservingCrlf $rcPath $newRcText
        }

        # 4. Bundle -------------------------------------------------------------
        Write-Step "Bundling Windows artifacts with rune bundle"
        $bundleArgs = @('bundle', '-p', 'nullpunkt', '--format', 'win-dir', '--format', 'win-zip', '--format', 'win-setup')
        if ($DryRun) {
            Write-Host "[dry-run] would remap local build paths (--remap-path-prefix) while bundling"
        }
        if ($rune) {
            $bundleDescription = "Build release bundles (win-dir, win-zip, win-setup)"
            if ($DryRun) {
                Invoke-External -Program $rune -Arguments $bundleArgs -Description $bundleDescription
            } else {
                Invoke-WithRemappedPaths $RepoRoot {
                    Invoke-External -Program $rune -Arguments $bundleArgs -Description $bundleDescription
                }
            }
        } else {
            Write-Host "[dry-run] would run: rune $($bundleArgs -join ' ')"
        }
        $bundleDir = Join-Path $RepoRoot 'target\bundle'
        $receiptPath = Join-Path $bundleDir 'nullpunkt.bundle.json'

        # 5. Sign manifest ------------------------------------------------------
        Write-Step "Building and signing latest.json with rune-update-sign manifest"
        $manifestPath = Join-Path $bundleDir 'latest.json'
        $manifestArgs = @(
            'manifest',
            '--app', 'nullpunkt',
            '--artifact', 'nullpunkt',
            '--channel', 'stable',
            '--version', $Version,
            '--sequence', "$sequence",
            '--from-bundle', "$receiptPath@$DownloadBase",
            '--key-env', 'NULLPUNKT_UPDATE_SEED',
            '-o', $manifestPath
        )
        if ($signTool) {
            Invoke-External -Program $signTool -Arguments $manifestArgs -Description "Sign latest.json (sequence $sequence)"
        } else {
            Write-Host "[dry-run] would run: rune-update-sign $($manifestArgs -join ' ')"
        }

        # Resolve uploaded artifact paths from the bundle receipt.
        $zipPath = Join-Path $bundleDir 'nullpunkt-windows-x86_64.zip'
        $setupPath = Join-Path $bundleDir 'nullpunkt-windows-x86_64-setup.exe'
        if (Test-Path $receiptPath) {
            $receipt = Get-Content -Raw $receiptPath | ConvertFrom-Json
            $zipArtifact = @($receipt.artifacts | Where-Object { $_.format -eq 'win-zip' }) | Select-Object -First 1
            $setupArtifact = @($receipt.artifacts | Where-Object { $_.format -eq 'win-setup' }) | Select-Object -First 1
            if ($zipArtifact) {
                $zipPath = if ([System.IO.Path]::IsPathRooted($zipArtifact.path)) { $zipArtifact.path } else { Join-Path $RepoRoot $zipArtifact.path }
            }
            if ($setupArtifact) {
                $setupPath = if ([System.IO.Path]::IsPathRooted($setupArtifact.path)) { $setupArtifact.path } else { Join-Path $RepoRoot $setupArtifact.path }
            }
        } elseif (-not $DryRun) {
            throw "bundle receipt not found: $receiptPath"
        }
        if (-not $DryRun) {
            foreach ($required in @($manifestPath, $zipPath, $setupPath)) {
                if (-not (Test-Path $required)) {
                    throw "expected release artifact not found: $required"
                }
            }
        }

        # The zip is compressed; it holds the same exe as the win-dir.
        $winDirExe = Join-Path $bundleDir 'nullpunkt-windows-x86_64\nullpunkt.exe'
        if ($DryRun) {
            Write-Host "[dry-run] would scan the win-dir exe, win-setup exe and latest.json for local build paths"
        } else {
            Assert-NoLocalPaths $RepoRoot @($winDirExe, $setupPath, $manifestPath)
            Write-Host "No local build paths found in the release artifacts."
        }

        # 6. Commit, tag, push --------------------------------------------------
        Write-Step "Committing the version bump and creating tag $tag"
        $versionChanged = ($newCargoText -ne $cargoText) -or ($newRcText -ne $rcText)
        $addArgs = @('add', 'Cargo.toml', 'Cargo.lock', 'crates/app/assets/nullpunkt.rc')
        Invoke-External -Program 'git' -Arguments $addArgs -Description "Stage version bump"
        if ($DryRun) {
            if ($versionChanged) {
                Invoke-External -Program 'git' -Arguments @('commit', '-m', "Release $Version") -Description "Commit release version bump"
            } else {
                Write-Host "[dry-run] the version is already $Version; the bump commit would be skipped"
            }
        } else {
            $nativePreference = Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue
            if ($nativePreference) {
                $previousNativePreference = $nativePreference.Value
                $PSNativeCommandUseErrorActionPreference = $false
            }
            & git diff --cached --quiet
            $stagedExit = $LASTEXITCODE
            if ($nativePreference) {
                $PSNativeCommandUseErrorActionPreference = $previousNativePreference
            }
            if ($stagedExit -eq 0) {
                Write-Host "The version is already $Version; skipping the bump commit."
            } elseif ($stagedExit -eq 1) {
                Invoke-External -Program 'git' -Arguments @('commit', '-m', "Release $Version") -Description "Commit release version bump"
            } else {
                throw "git diff --cached --quiet failed (exit code $stagedExit)"
            }
        }
        Invoke-External -Program 'git' -Arguments @('tag', '-a', $tag, '-m', "Nullpunkt $Version") -Description "Create annotated tag $tag"
        Invoke-External -Program 'git' -Arguments @('push', 'origin', 'HEAD') -Description "Push release commit"
        Invoke-External -Program 'git' -Arguments @('push', 'origin', $tag) -Description "Push tag $tag"

        # 7. GitHub release -----------------------------------------------------
        Write-Step "Publishing GitHub release $tag"
        $releaseArgs = @(
            'release', 'create', $tag,
            $manifestPath,
            $zipPath,
            $setupPath,
            '--repo', "$GithubOwner/$GithubRepo",
            '--title', "Nullpunkt $Version",
            '--generate-notes'
        )
        if ($gh) {
            Invoke-External -Program $gh -Arguments $releaseArgs -Description "Create GitHub release $tag and upload latest.json, win-zip and win-setup"
        } else {
            Write-Host "[dry-run] would run: gh $($releaseArgs -join ' ')"
        }

        Write-Step "Done"
        if ($DryRun) {
            Write-Host "[dry-run] No files were changed and nothing was committed, pushed or uploaded."
        } else {
            Write-Host "Released Nullpunkt $Version as $tag."
        }
    } finally {
        Pop-Location
    }
} catch {
    Write-Host ""
    Write-Host "release failed: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
