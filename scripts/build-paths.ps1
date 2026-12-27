# Keeps the builder's local paths out of released binaries.
# Dot-source this file; it only defines functions.

function Get-LocalPathRoots([string]$RepoRoot) {
    $userHome = [Environment]::GetFolderPath('UserProfile')
    $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $userHome '.rustup' }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $userHome '.cargo' }

    # Broadest first: rustc lets the last matching --remap-path-prefix win.
    $roots = @(
        @{ Kind = 'user profile'; Path = $userHome; Target = '/home' },
        @{ Kind = 'rustup home'; Path = $rustupHome; Target = '/rustup' },
        @{ Kind = 'cargo home'; Path = $cargoHome; Target = '/cargo' },
        @{ Kind = 'repository root'; Path = $RepoRoot; Target = '/nullpunkt' }
    )
    foreach ($root in $roots) {
        $absolute = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($root.Path)
        $root.Path = [System.IO.Path]::GetFullPath($absolute).TrimEnd('\', '/')
        $root
    }
}

function Get-PathRemapFlags([string]$RepoRoot) {
    foreach ($root in (Get-LocalPathRoots $RepoRoot)) {
        "--remap-path-prefix=$($root.Path)=$($root.Target)"
    }
}

function Invoke-WithRemappedPaths([string]$RepoRoot, [scriptblock]$Action) {
    $separator = [string][char]0x1f
    $previous = $env:CARGO_ENCODED_RUSTFLAGS

    # Same precedence as cargo: CARGO_ENCODED_RUSTFLAGS, then RUSTFLAGS.
    $existing = @()
    if ($previous) {
        $existing = @($previous.Split([char]0x1f))
    } elseif ($env:RUSTFLAGS) {
        $existing = @($env:RUSTFLAGS -split '\s+' | Where-Object { $_ })
    }
    $combined = @($existing) + @(Get-PathRemapFlags $RepoRoot)

    try {
        # The encoded form keeps paths with spaces intact. This variable overrides
        # rustflags from cargo config files, which the repository does not have.
        $env:CARGO_ENCODED_RUSTFLAGS = $combined -join $separator
        & $Action
    } finally {
        if ($null -eq $previous) {
            Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_ENCODED_RUSTFLAGS = $previous
        }
    }
}

function Assert-NoLocalPaths([string]$RepoRoot, [string[]]$Files) {
    # Latin-1 maps every byte to one char, so IndexOf works as a byte search.
    $latin1 = [System.Text.Encoding]::GetEncoding(28591)
    $encodings = @([System.Text.Encoding]::UTF8, [System.Text.Encoding]::Unicode)

    $needles = @(
        foreach ($root in (Get-LocalPathRoots $RepoRoot)) {
            $backslashed = $root.Path.Replace('/', '\')
            foreach ($separator in @('\', '/', '\\')) {
                $variant = $backslashed.Replace('\', $separator)
                foreach ($encoding in $encodings) {
                    @{ Kind = $root.Kind; Text = $latin1.GetString($encoding.GetBytes($variant)) }
                }
            }
        }
    )

    foreach ($file in $Files) {
        # Only the file name is reported: the full path is itself a local path.
        $name = Split-Path -Leaf $file
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
            throw "cannot scan for local paths, file is missing: $name"
        }
        $fullName = (Resolve-Path -LiteralPath $file).ProviderPath
        $content = $latin1.GetString([System.IO.File]::ReadAllBytes($fullName))
        $found = @(
            foreach ($needle in $needles) {
                if ($content.IndexOf($needle.Text, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    $needle.Kind
                }
            }
        ) | Select-Object -Unique
        if ($found) {
            throw "$name contains local build paths ($($found -join ', ')); refusing to publish it"
        }
    }
}
