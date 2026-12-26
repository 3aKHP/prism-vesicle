param(
    [Parameter(Mandatory = $true)]
    [string]$InstallerPath,
    [string]$SmokeRoot = (Join-Path $PWD "smoke\installer"),
    [string]$CanonicalIcon = "",
    [string]$ExpectedVersion = ""
)

$ErrorActionPreference = "Stop"
$InstallerPath = (Resolve-Path $InstallerPath).Path
$SmokeRoot = [System.IO.Path]::GetFullPath($SmokeRoot)
$InstallDir = Join-Path $SmokeRoot "installed"
$ProjectDir = Join-Path $SmokeRoot "project"
$ConfigDir = Join-Path $SmokeRoot "isolated-config"
$InstallLog = Join-Path $SmokeRoot "install.log"
$UpgradeLog = Join-Path $SmokeRoot "upgrade.log"
$UninstallLog = Join-Path $SmokeRoot "uninstall.log"
$OriginalProcessPath = $env:Path
$UserConfigDir = Join-Path $env:APPDATA "prism-vesicle"
$Sentinel = Join-Path $UserConfigDir ("installer-smoke-" + [guid]::NewGuid().ToString("N") + ".txt")
$ProjectSentinel = Join-Path $ProjectDir "keep-after-uninstall.txt"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if (-not [string]::IsNullOrWhiteSpace($ExpectedVersion)) {
    $TargetVersion = $ExpectedVersion.Trim()
}
else {
    $TargetVersion = [string](Get-Content -LiteralPath (Join-Path $RepoRoot "package.json") -Raw | ConvertFrom-Json).version
}

function Invoke-CheckedProcess {
    param([string]$FilePath, [string[]]$Arguments)
    $process = Start-Process -FilePath $FilePath -ArgumentList $Arguments -Wait -PassThru -NoNewWindow
    if ($process.ExitCode -ne 0) {
        throw "$FilePath exited with $($process.ExitCode)."
    }
}

function Test-UserPathEntry {
    param([string]$Entry)
    $target = $Entry.TrimEnd("\").ToLowerInvariant()
    $path = [Environment]::GetEnvironmentVariable("Path", "User")
    return @($path -split ";" | ForEach-Object { $_.Trim().TrimEnd("\").ToLowerInvariant() }) -contains $target
}

function Assert-ExplorerIntegration {
    param([string]$Executable)
    $DirectoryMenuKey = "Registry::HKEY_CURRENT_USER\Software\Classes\Directory\shell\PrismVesicle"
    $BackgroundMenuKey = "Registry::HKEY_CURRENT_USER\Software\Classes\Directory\Background\shell\PrismVesicle"
    if (-not (Test-Path -LiteralPath $DirectoryMenuKey)) { throw "Directory context menu was not registered." }
    if (-not (Test-Path -LiteralPath $BackgroundMenuKey)) { throw "Directory background context menu was not registered." }
    $DirectoryCommand = (Get-Item -LiteralPath (Join-Path $DirectoryMenuKey "command")).GetValue("")
    $BackgroundCommand = (Get-Item -LiteralPath (Join-Path $BackgroundMenuKey "command")).GetValue("")
    $DirectoryIcon = (Get-Item -LiteralPath $DirectoryMenuKey).GetValue("Icon")
    $BackgroundIcon = (Get-Item -LiteralPath $BackgroundMenuKey).GetValue("Icon")
    if ($DirectoryCommand -ne ('"' + $Executable + '" "%1"')) {
        throw "Directory context menu command is incorrect: $DirectoryCommand"
    }
    if ($BackgroundCommand -ne ('"' + $Executable + '" "%V"')) {
        throw "Directory background context menu command is incorrect: $BackgroundCommand"
    }
    if ($DirectoryIcon -ne $IconFile) { throw "Directory context menu icon is incorrect: $DirectoryIcon" }
    if ($BackgroundIcon -ne $IconFile) { throw "Directory background context menu icon is incorrect: $BackgroundIcon" }
}

New-Item -ItemType Directory -Force $SmokeRoot, $ProjectDir, $ConfigDir, $UserConfigDir | Out-Null
Set-Content -LiteralPath $Sentinel -Value "preserve user configuration"
Set-Content -LiteralPath $ProjectSentinel -Value "preserve project data"

try {
    Invoke-CheckedProcess $InstallerPath @(
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/DIR=$InstallDir",
        "/LOG=$InstallLog"
    )

    $Executable = Join-Path $InstallDir "vesicle.exe"
    $IconFile = Join-Path $InstallDir "prism-vesicle.ico"
    foreach ($required in @($Executable, $IconFile, (Join-Path $InstallDir "harness-manifest.json"), (Join-Path $InstallDir "assets"), (Join-Path $InstallDir "host-assets"), (Join-Path $InstallDir "host-assets\skills\vesicle-docs\SKILL.md"), (Join-Path $InstallDir "host-assets\skills\vesicle-docs\references\index.md"), (Join-Path $InstallDir "unins000.exe"))) {
        if (-not (Test-Path -LiteralPath $required)) { throw "Installed payload is missing: $required" }
    }
    if ($CanonicalIcon -ne "") {
        if ((Get-FileHash -LiteralPath $IconFile -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath (Resolve-Path $CanonicalIcon).Path -Algorithm SHA256).Hash) { throw "Installed icon does not match the canonical ICO." }
        $Verifier = Join-Path $PSScriptRoot "..\check\check-windows-brand.ps1"
        $VerifierArgs = @{
            CanonicalIcon = (Resolve-Path $CanonicalIcon).Path
            Executable    = $Executable
            Uninstaller   = (Join-Path $InstallDir "unins000.exe")
        }
        if (-not [string]::IsNullOrWhiteSpace($ExpectedVersion)) {
            $VerifierArgs.ExpectedVersion = $TargetVersion
        }
        & $Verifier @VerifierArgs
    }
    if (-not (Test-UserPathEntry $InstallDir)) { throw "The per-user PATH does not contain the install directory." }
    $DirectoryMenuKey = "Registry::HKEY_CURRENT_USER\Software\Classes\Directory\shell\PrismVesicle"
    $BackgroundMenuKey = "Registry::HKEY_CURRENT_USER\Software\Classes\Directory\Background\shell\PrismVesicle"
    Assert-ExplorerIntegration $Executable
    $UninstallKey = "Registry::HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Uninstall\{C573D44C-8972-4F71-9027-BD0A1F6C9752}_is1"
    if (-not (Test-Path -LiteralPath $UninstallKey)) { throw "Apps & Features uninstall entry was not registered." }
    $UninstallEntry = Get-Item -LiteralPath $UninstallKey
    $ExpectedDisplayName = "Prism Vesicle $TargetVersion"
    if ($UninstallEntry.GetValue("DisplayName") -ne $ExpectedDisplayName) {
        throw "Apps & Features display name is incorrect: $($UninstallEntry.GetValue("DisplayName"))"
    }
    if ($UninstallEntry.GetValue("DisplayIcon") -ne $IconFile) { throw "Apps & Features icon is incorrect: $($UninstallEntry.GetValue("DisplayIcon"))" }
    $StartMenu = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Prism Vesicle"
    $Shell = New-Object -ComObject WScript.Shell
    foreach ($shortcutName in @("Configure Prism Vesicle.lnk", "Prism Vesicle Doctor.lnk", "Uninstall Prism Vesicle.lnk")) {
        $shortcutPath = Join-Path $StartMenu $shortcutName
        if (-not (Test-Path -LiteralPath $shortcutPath)) { throw "Start Menu shortcut is missing: $shortcutPath" }
        $shortcut = $Shell.CreateShortcut($shortcutPath)
        if (-not $shortcut.IconLocation.StartsWith($IconFile, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Start Menu shortcut icon is incorrect for $shortcutName`: $($shortcut.IconLocation)"
        }
    }

    $LegacyShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Prism Vesicle\Prism Vesicle.lnk"
    New-Item -ItemType Directory -Force (Split-Path $LegacyShortcut) | Out-Null
    Set-Content -LiteralPath $LegacyShortcut -Value "legacy shortcut"
    Set-Content -LiteralPath (Join-Path $InstallDir "prism-vesicle.exe") -Value "legacy executable"
    Set-Content -LiteralPath (Join-Path $InstallDir "vesicle.cmd") -Value "legacy command wrapper"
    Invoke-CheckedProcess $InstallerPath @(
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/DIR=$InstallDir",
        "/LOG=$UpgradeLog"
    )
    foreach ($legacy in @($LegacyShortcut, (Join-Path $InstallDir "prism-vesicle.exe"), (Join-Path $InstallDir "vesicle.cmd"))) {
        if (Test-Path -LiteralPath $legacy) { throw "Upgrade left a legacy launcher behind: $legacy" }
    }
    if (-not (Test-Path -LiteralPath $Executable)) { throw "Upgrade removed the installed vesicle executable." }
    Assert-ExplorerIntegration $Executable

    $MachinePath = [Environment]::GetEnvironmentVariable("Path", "Machine")
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $env:Path = "$MachinePath;$UserPath"
    $PathProject = Join-Path $SmokeRoot "path-project"
    New-Item -ItemType Directory -Force $PathProject | Out-Null
    Push-Location $PathProject
    try {
        $ResolvedCommand = Get-Command vesicle -CommandType Application -ErrorAction Stop
        if ($ResolvedCommand.Source -ne $Executable) {
            throw "PATH resolved vesicle to an unexpected command: $($ResolvedCommand.Source)"
        }
        & vesicle assets materialize assets/prompts/shared/vesicle-base.md
        if ($LASTEXITCODE -ne 0) { throw "PATH-resolved vesicle command failed." }
        if (-not (Test-Path -LiteralPath (Join-Path $PathProject "assets\prompts\shared\vesicle-base.md"))) {
            throw "PATH-resolved vesicle command did not use the invocation directory as the project root."
        }
    }
    finally {
        Pop-Location
    }

    $ExampleProviders = Join-Path $RepoRoot "docs\examples\providers.yaml"
    if (-not (Test-Path -LiteralPath $ExampleProviders -PathType Leaf)) {
        throw "Example provider registry is missing: $ExampleProviders"
    }
    Copy-Item -LiteralPath $ExampleProviders -Destination (Join-Path $ConfigDir "providers.yaml") -Force

    $OriginalVesicleConfigDir = $env:VESICLE_CONFIG_DIR
    $OriginalVesicleProvidersFile = $env:VESICLE_PROVIDERS_FILE
    Push-Location $ProjectDir
    try {
        $env:VESICLE_CONFIG_DIR = $ConfigDir
        Remove-Item Env:VESICLE_PROVIDERS_FILE -ErrorAction SilentlyContinue
        $VersionOutput = (& $Executable --version | Out-String).Trim()
        if ($LASTEXITCODE -ne 0) { throw "Installed --version failed." }
        if ($VersionOutput -ne $TargetVersion) {
            throw "Installed --version mismatch: '$VersionOutput', expected '$TargetVersion'."
        }
        & $Executable doctor
        if ($LASTEXITCODE -ne 0) { throw "Installed doctor failed." }
        $SkillsOutput = (& $Executable skills list | Out-String)
        if ($LASTEXITCODE -ne 0) { throw "Installed skills list failed." }
        if ($SkillsOutput -notmatch '\bvesicle-docs\b') {
            throw "Installed skills list did not discover vesicle-docs from host-assets."
        }
        & $Executable debug markdown-runtime
        if ($LASTEXITCODE -ne 0) { throw "Installed markdown runtime diagnostic failed." }
        & $Executable assets status
        if ($LASTEXITCODE -ne 0) { throw "Installed assets status failed." }
        & $Executable prompt shape --engine etl
        if ($LASTEXITCODE -ne 0) { throw "Installed prompt shape failed." }
    }
    finally {
        Pop-Location
        if ($null -ne $OriginalVesicleConfigDir) {
            $env:VESICLE_CONFIG_DIR = $OriginalVesicleConfigDir
        }
        else {
            Remove-Item Env:VESICLE_CONFIG_DIR -ErrorAction SilentlyContinue
        }
        if ($null -ne $OriginalVesicleProvidersFile) {
            $env:VESICLE_PROVIDERS_FILE = $OriginalVesicleProvidersFile
        }
        else {
            Remove-Item Env:VESICLE_PROVIDERS_FILE -ErrorAction SilentlyContinue
        }
    }

    $Uninstaller = Join-Path $InstallDir "unins000.exe"
    Invoke-CheckedProcess $Uninstaller @(
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/LOG=$UninstallLog"
    )

    if (Test-Path -LiteralPath $Executable) { throw "Uninstall left the application executable behind." }
    if (Test-Path -LiteralPath $IconFile) { throw "Uninstall left the installed brand icon behind." }
    if (Test-UserPathEntry $InstallDir) { throw "Uninstall left the install directory in the per-user PATH." }
    if (Test-Path -LiteralPath $DirectoryMenuKey) { throw "Uninstall left the directory context menu behind." }
    if (Test-Path -LiteralPath $BackgroundMenuKey) { throw "Uninstall left the directory background context menu behind." }
    if (-not (Test-Path -LiteralPath $Sentinel)) { throw "Uninstall removed user configuration data." }
    if (-not (Test-Path -LiteralPath $ProjectSentinel)) { throw "Uninstall removed project data." }
    Write-Host "Windows installer smoke passed: $InstallerPath"
}
finally {
    $env:Path = $OriginalProcessPath
    Remove-Item -LiteralPath $Sentinel -Force -ErrorAction SilentlyContinue
}
