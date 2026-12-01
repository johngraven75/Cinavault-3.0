[CmdletBinding()]

param(

    [string]$Destination,
    
    [string]$MsiUrl = 'https://download.wireguard.com/windows-client/wireguard-amd64-1.1.msi',
    
    [switch]$ForceDownload
    
)

Set-StrictMode -Version Latest

$ErrorActionPreference = 'Stop'

if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) { throw 'The bundled WireGuard engine can only be prepared on Windows.' }

$scriptPath = $MyInvocation.MyCommand.Path

if ([string]::IsNullOrWhiteSpace($scriptPath)) { throw 'Unable to resolve the WireGuard preparation script directory.' }

$scriptDirectory = Split-Path -Parent $scriptPath

. (Join-Path $scriptDirectory 'prepare-wireguard.helpers.ps1')

if ([string]::IsNullOrWhiteSpace($Destination)) { $Destination = Join-Path $scriptDirectory '..\src-tauri\tools\wireguard\wireguard.exe' }

$destinationPath = [System.IO.Path]::GetFullPath($Destination)

if (-not $ForceDownload -and (Test-OfficialWireGuardBinary -Path $destinationPath)) {

    $existingHash = (Get-FileHash -LiteralPath $destinationPath -Algorithm SHA256).Hash.ToLowerInvariant()
    
    Write-Host "Official WireGuard engine already prepared: $destinationPath"
    
    Write-Host "SHA-256: $existingHash"
    
    exit 0
    
}

$programFilesX86 = [System.Environment]::GetEnvironmentVariable('ProgramFiles(x86)')

$installedCandidates = @((Join-Path $env:ProgramFiles 'WireGuard\wireguard.exe'))

if ($programFilesX86) { $installedCandidates += Join-Path $programFilesX86 'WireGuard\wireguard.exe' }

$source = $null

if (-not $ForceDownload) { $source = $installedCandidates | Where-Object { Test-OfficialWireGuardBinary -Path $_ } | Select-Object -First 1 }

$temporaryRoot = Join-Path ([System.IO.Path]::GetTempPath()) "cinavault-wireguard-$([guid]::NewGuid().ToString('N'))"

New-Item -ItemType Directory -Path $temporaryRoot -Force | Out-Null

try {

    if (-not $source) {

        $msiPath = Join-Path $temporaryRoot 'wireguard-amd64.msi'

        $extractionPath = Join-Path $temporaryRoot 'extracted'

        New-Item -ItemType Directory -Path $extractionPath -Force | Out-Null

        Write-Host "Downloading the official WireGuard MSI from $MsiUrl"

        Invoke-WebRequest -Uri $MsiUrl -OutFile $msiPath -UseBasicParsing

        Assert-AuthenticodeSignature -Path $msiPath -Label 'Downloaded WireGuard MSI'

        # The official MSI (verified 2026-11-30: Media table Cabinet
        # `#cab1.cab`, embedded stream, 2,768,961 bytes) carries exactly two
        # files at the cabinet root, `wg.exe` and `wireguard.exe`
        # (9,257,080 bytes, ProductName `WireGuard`, signed by WireGuard
        # LLC). A plain `msiexec /a` admin install should therefore land
        # `<TARGETDIR>\WireGuard\wireguard.exe`, and the recursive search
        # below should find it. Health-check run #30 still failed here with
        # "not found", so extraction is now attempted three independent
        # ways and every attempt reports what it actually produced instead
        # of failing silently: (1) 7-Zip straight out of the MSI, (2) the
        # `msiexec /a` admin install with a verbose log, (3) the embedded
        # `cab1.cab` stream pulled from the MSI and expanded with the
        # inbox `expand.exe`. Every candidate is validated with
        # Test-OfficialWireGuardBinary; a file that is present but fails
        # validation is reported with its rejection reason.
        $diagnostics = [System.Collections.Generic.List[string]]::new()

        function Find-OfficialWireGuardBinary {
            param([Parameter(Mandatory = $true)][string]$Root, [Parameter(Mandatory = $true)][string]$Label)
            if (-not (Test-Path -LiteralPath $Root)) {
                $diagnostics.Add("$Label tree is missing: $Root")
                return $null
            }
            $inventory = @(Get-ChildItem -LiteralPath $Root -Recurse -File -ErrorAction SilentlyContinue | Select-Object -First 25)
            $diagnostics.Add("$Label tree holds $($inventory.Count) file(s) (first 25 shown): $(($inventory | ForEach-Object { "$($_.FullName) [$($_.Length) bytes]" }) -join '; ')")
            $candidates = @(Get-ChildItem -LiteralPath $Root -Recurse -File -Filter wireguard.exe -ErrorAction SilentlyContinue)
            if ($candidates.Count -eq 0) {
                $diagnostics.Add("$Label tree contains no wireguard.exe")
                return $null
            }
            foreach ($candidate in $candidates) {
                if (Test-OfficialWireGuardBinary -Path $candidate.FullName) {
                    return $candidate.FullName
                }
                $reason = Get-WireGuardBinaryRejectionReason -Path $candidate.FullName
                $diagnostics.Add("$Label rejected $($candidate.FullName): $reason")
            }
            return $null
        }

        function Get-WireGuardBinaryRejectionReason {
            param([Parameter(Mandatory = $true)][string]$Path)
            if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return 'file is missing' }
            $item = Get-Item -LiteralPath $Path
            if ($item.Length -lt 1MB) { return "too small ($($item.Length) bytes, need >= 1 MB)" }
            if ($item.VersionInfo.ProductName -notmatch '(?i)WireGuard') { return "ProductName is '$($item.VersionInfo.ProductName)', not WireGuard" }
            try {
                $signature = Get-CodeSignature -Path $Path
                if ($signature.Status -ne 'Valid') { return "Authenticode status is $($signature.Status)" }
                if (-not (Test-OfficialWireGuardSignerSubject $signature)) { return "signer '$($signature.PublisherIdentity)' is not an official WireGuard publisher" }
                return 'passed all checks (unexpected rejection)'
            } catch {
                return "signature check threw: $($_.Exception.Message)"
            }
        }

        function Expand-EmbeddedWireGuardCab {
            param([Parameter(Mandatory = $true)][string]$Msi, [Parameter(Mandatory = $true)][string]$DestinationDirectory)
            # Pull the embedded `#cab1.cab` stream out of the MSI with the
            # Windows Installer COM API and expand it with inbox expand.exe.
            # Best effort: any failure here only adds diagnostics.
            $installer = $null
            $database = $null
            $cabPath = Join-Path $DestinationDirectory 'cab1.cab'
            try {
                $installer = New-Object -ComObject WindowsInstaller.Installer
                $database = $installer.OpenDatabase($Msi, 0)
                $view = $database.OpenView("SELECT Data FROM _Streams WHERE Name = 'cab1.cab'")
                $view.Execute()
                $record = $view.Fetch()
                if ($null -eq $record) { throw 'cab1.cab stream was not found in the MSI' }
                $size = $record.DataSize(1)
                $adoStream = New-Object -ComObject ADODB.Stream
                $adoStream.Type = 1
                $adoStream.Open()
                try {
                    $record.ReadStream(1, $size, $adoStream)
                    $adoStream.SaveToFile($cabPath, 2)
                } finally {
                    $adoStream.Close()
                }
                $view.Close()
            } finally {
                if ($null -ne $database) { [System.Runtime.InteropServices.Marshal]::ReleaseComObject($database) | Out-Null }
                if ($null -ne $installer) { [System.Runtime.InteropServices.Marshal]::ReleaseComObject($installer) | Out-Null }
            }
            if (-not (Test-Path -LiteralPath $cabPath)) { throw 'cab1.cab stream could not be written' }
            $expand = Start-Process expand.exe -ArgumentList "`"$cabPath`" -F:wireguard.exe `"$DestinationDirectory`"" -Wait -PassThru -NoNewWindow
            if ($expand.ExitCode -ne 0) { throw "expand.exe failed with exit code $($expand.ExitCode)." }
        }

        $sevenZip = Get-Command 7z.exe -ErrorAction SilentlyContinue
        if ($sevenZip) {
            $sevenZipPath = $sevenZip.Source
            $sevenZipExtractionPath = Join-Path $temporaryRoot '7z-extracted'
            New-Item -ItemType Directory -Path $sevenZipExtractionPath -Force | Out-Null
            & $sevenZipPath x $msiPath "-o$sevenZipExtractionPath" -y | Out-Host
            if ($LASTEXITCODE -eq 0) {
                $source = Find-OfficialWireGuardBinary -Root $sevenZipExtractionPath -Label '7-Zip'
            } else {
                $diagnostics.Add("7-Zip extraction failed with exit code $LASTEXITCODE")
            }
        } else {
            $diagnostics.Add('7z.exe was not found on PATH')
        }

        if (-not $source) {
            $msiLogPath = Join-Path $temporaryRoot 'msiexec.log'
            $msiArguments = "/a `"$msiPath`" /qn TARGETDIR=`"$extractionPath`" /l*v `"$msiLogPath`""
            $extract = Start-Process msiexec.exe -ArgumentList $msiArguments -Wait -PassThru
            if ($extract.ExitCode -ne 0) {
                $diagnostics.Add("msiexec /a failed with exit code $($extract.ExitCode)")
            } else {
                $source = Find-OfficialWireGuardBinary -Root $extractionPath -Label 'msiexec /a'
            }
            if (-not $source -and (Test-Path -LiteralPath $msiLogPath)) {
                $logTail = @(Get-Content -LiteralPath $msiLogPath -Tail 15 -ErrorAction SilentlyContinue)
                if ($logTail.Count -gt 0) { $diagnostics.Add("msiexec log tail: $($logTail -join ' | ')") }
            }
        }

        if (-not $source) {
            $cabExtractionPath = Join-Path $temporaryRoot 'cab-extracted'
            New-Item -ItemType Directory -Path $cabExtractionPath -Force | Out-Null
            try {
                Expand-EmbeddedWireGuardCab -Msi $msiPath -DestinationDirectory $cabExtractionPath
                $source = Find-OfficialWireGuardBinary -Root $cabExtractionPath -Label 'embedded cab1.cab'
            } catch {
                $diagnostics.Add("embedded cab1.cab extraction failed: $($_.Exception.Message)")
            }
        }

        if (-not $source) {
            $detail = $diagnostics -join "`n"
            throw "The signed official WireGuard executable was not found in the extracted MSI.`nDiagnostics:`n$detail"
        }

    }
    
    $stagedPath = Join-Path $temporaryRoot 'wireguard.exe'
    
    Copy-Item -LiteralPath $source -Destination $stagedPath -Force
    
    if (-not (Test-OfficialWireGuardBinary -Path $stagedPath)) { throw 'The staged WireGuard executable failed publisher, product, size, or signature validation.' }
    
    $destinationDirectory = Split-Path -Parent $destinationPath
    
    New-Item -ItemType Directory -Path $destinationDirectory -Force | Out-Null
    
    Copy-Item -LiteralPath $stagedPath -Destination $destinationPath -Force
    
    if (-not (Test-OfficialWireGuardBinary -Path $destinationPath)) { throw 'The copied WireGuard executable failed final validation.' }
    
    $hash = (Get-FileHash -LiteralPath $destinationPath -Algorithm SHA256).Hash.ToLowerInvariant()
    
    Write-Host "Prepared official WireGuard engine: $destinationPath"
    
    Write-Host "SHA-256: $hash"
    
} finally { if (Test-Path -LiteralPath $temporaryRoot) { Remove-Item -LiteralPath $temporaryRoot -Recurse -Force } }






































