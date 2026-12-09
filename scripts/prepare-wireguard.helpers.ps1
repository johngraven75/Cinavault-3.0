[CmdletBinding()]
param()

Set-StrictMode -Version Latest

$script:OfficialWireGuardSignerNames = @(
    'wireguard llc',
    'jason a. donenfeld'
)

$script:OfficialWireGuardSignerSubjects = @(
    'cn=wireguard llc, o=wireguard llc',
    'cn=jason a. donenfeld'
)

function Get-SigntoolLeafPublisherIdentity {
    param([AllowEmptyCollection()][AllowEmptyString()][string[]]$Output)

    # signtool verify /v lists the signing certificate chain root-first and the
    # signing (leaf) certificate last, before any timestamp chain. The publisher
    # identity is that leaf's "Issued to" name; taking the first "Issued to" in
    # the whole output returns the root CA instead and rejects genuine binaries.
    $inSigningChain = $false
    $sawSigningChain = $false
    $leafPublisherIdentity = $null
    foreach ($line in $Output) {
        if ($line -match 'Signing Certificate Chain:') {
            $inSigningChain = $true
            $sawSigningChain = $true
            continue
        }
        if ($inSigningChain -and ($line -match '^\s*Timestamp Verified by:' -or $line -match '^The signature is timestamped')) {
            break
        }
        if ($inSigningChain -and $line -match '^\s*Issued to:\s*(.+)$') {
            $leafPublisherIdentity = $Matches[1].Trim()
        }
    }
    if ($sawSigningChain) {
        return $leafPublisherIdentity
    }

    # Output without a chain section names a single signer; use its first
    # "Issued to" entry.
    foreach ($line in $Output) {
        if ($line -match '^\s*Issued to:\s*(.+)$') {
            return $Matches[1].Trim()
        }
    }
    return $null
}

function Get-FileSha256 {
    param([Parameter(Mandatory = $true)][string]$Path)

    # Get-FileHash is not available in every PowerShell session this script
    # runs in (it was missing on a CI runner, failing the final step after the
    # binary had already validated), so compute the digest with the framework.
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $sha256 = [System.Security.Cryptography.SHA256]::Create()
        try {
            $hashBytes = $sha256.ComputeHash($stream)
        }
        finally {
            $sha256.Dispose()
        }
    }
    finally {
        $stream.Dispose()
    }
    return ([System.BitConverter]::ToString($hashBytes)).Replace('-', '').ToLowerInvariant()
}

function Get-CodeSignature {
    param([Parameter(Mandatory = $true)][string]$Path)

    try {
        Import-Module Microsoft.PowerShell.Security -ErrorAction Stop
        $signature = Get-AuthenticodeSignature -LiteralPath $Path
        return [pscustomobject]@{
            Status = [string]$signature.Status
            SignerCertificate = $signature.SignerCertificate
            PublisherIdentity = Get-SignerPublisherIdentity -SignerCertificate $signature.SignerCertificate
        }
    }
    catch {
        Write-Verbose "Get-AuthenticodeSignature could not validate $Path ($($_.Exception.Message)); falling back to signtool.exe."
        $signatureToolCommand = Get-Command signtool.exe -ErrorAction SilentlyContinue | Select-Object -First 1
        $signatureToolPath = if ($signatureToolCommand) { $signatureToolCommand.Source } else { $null }
        if ([string]::IsNullOrWhiteSpace($signatureToolPath)) {
            $windowsKitsProgramFiles = [System.Environment]::GetEnvironmentVariable('ProgramFiles(x86)')
            $windowsKitsRoot = if ($windowsKitsProgramFiles) { Join-Path $windowsKitsProgramFiles 'Windows Kits\10\bin' } else { $null }
            if ($windowsKitsRoot -and (Test-Path -LiteralPath $windowsKitsRoot)) {
                $signatureToolPath = Get-ChildItem -LiteralPath $windowsKitsRoot -Recurse -File -Filter signtool.exe -ErrorAction SilentlyContinue |
                    Where-Object { $_.FullName -match '\\x64\\signtool\.exe$' } |
                    Sort-Object FullName -Descending |
                    Select-Object -First 1 -ExpandProperty FullName
            }
        }
        if ([string]::IsNullOrWhiteSpace($signatureToolPath)) {
            throw "Unable to validate the Authenticode signature for $Path because Microsoft.PowerShell.Security and signtool.exe are unavailable. $($_.Exception.Message)"
        }

        $stdoutPath = [System.IO.Path]::GetTempFileName()
        $stderrPath = [System.IO.Path]::GetTempFileName()
        $quotedPath = '"{0}"' -f $Path.Replace('"', '""')
        $signatureToolArguments = "verify /pa /v $quotedPath"
        $process = $null
        try {
            $process = Start-Process -FilePath $signatureToolPath `
                -ArgumentList $signatureToolArguments `
                -NoNewWindow `
                -Wait `
                -PassThru `
                -RedirectStandardOutput $stdoutPath `
                -RedirectStandardError $stderrPath

            $stdout = Get-Content -LiteralPath $stdoutPath -Raw -ErrorAction SilentlyContinue
            $stderr = Get-Content -LiteralPath $stderrPath -Raw -ErrorAction SilentlyContinue
            $output = @()
            if (-not [string]::IsNullOrWhiteSpace($stdout)) {
                $output += $stdout -split '\r?\n'
            }
            if (-not [string]::IsNullOrWhiteSpace($stderr)) {
                $output += $stderr -split '\r?\n'
            }
            if ($process.ExitCode -ne 0) {
                throw "signtool.exe could not validate the Authenticode signature for $Path. $($output -join [Environment]::NewLine)"
            }
        }
        finally {
            if ($process) {
                $process.Dispose()
            }
            foreach ($temporaryPath in @($stdoutPath, $stderrPath)) {
                if (Test-Path -LiteralPath $temporaryPath) {
                    Remove-Item -LiteralPath $temporaryPath -Force -ErrorAction SilentlyContinue
                }
            }
        }

        $publisherIdentity = Get-SigntoolLeafPublisherIdentity -Output $output
        $subjectLine = ($output | Where-Object { $_ -match '^\s*Subject:\s*(.+)$' } | Select-Object -First 1)
        $subject = if ($subjectLine -and $subjectLine -match '^\s*Subject:\s*(.+)$') {
            $Matches[1].Trim()
        }
        else {
            $publisherIdentity
        }
        if ([string]::IsNullOrWhiteSpace($publisherIdentity) -or [string]::IsNullOrWhiteSpace($subject)) {
            throw "signtool.exe could not determine the signer identity for $Path. $($output -join [Environment]::NewLine)"
        }
        return [pscustomobject]@{
            Status = 'Valid'
            SignerCertificate = [pscustomobject]@{
                Subject = $subject
            }
            PublisherIdentity = $publisherIdentity
        }
    }
}

function Get-SignerPublisherIdentity {
    param($SignerCertificate)

    if ($null -eq $SignerCertificate) {
        return $null
    }

    if ($SignerCertificate.PSObject.Methods.Name -contains 'GetNameInfo') {
        try {
            $simpleName = $SignerCertificate.GetNameInfo(
                [System.Security.Cryptography.X509Certificates.X509NameType]::SimpleName,
                $false
            )
            if (-not [string]::IsNullOrWhiteSpace($simpleName)) {
                return $simpleName.Trim()
            }
        }
        catch {
        }
    }

    if ($SignerCertificate.PSObject.Properties.Name -contains 'SimpleName' -and
        -not [string]::IsNullOrWhiteSpace($SignerCertificate.SimpleName)) {
        return $SignerCertificate.SimpleName.Trim()
    }

    if (-not [string]::IsNullOrWhiteSpace($SignerCertificate.Subject)) {
        try {
            $distinguishedName = [System.Security.Cryptography.X509Certificates.X500DistinguishedName]::new($SignerCertificate.Subject)
            $decodedSubject = $distinguishedName.Decode(
                [System.Security.Cryptography.X509Certificates.X500DistinguishedNameFlags]::UseNewLines
            )
            $commonName = $decodedSubject -split '\r?\n' |
                Where-Object { $_ -match '^\s*CN=' } |
                Select-Object -First 1
            if ($commonName -and $commonName -match '^\s*CN=(.+)$') {
                return $Matches[1].Trim()
            }
        }
        catch {
        }
    }

    return $SignerCertificate.Subject
}

function Get-NormalizedSignerSubject {
    param($SignerCertificate)

    if ($null -eq $SignerCertificate -or [string]::IsNullOrWhiteSpace($SignerCertificate.Subject)) {
        return $null
    }

    try {
        return ([System.Security.Cryptography.X509Certificates.X500DistinguishedName]::new($SignerCertificate.Subject)).Name
    }
    catch {
        return $null
    }
}

function Get-SubjectCommonName {
    param($Subject)

    if ([string]::IsNullOrWhiteSpace($Subject)) {
        return $null
    }

    foreach ($part in ($Subject -split ',')) {
        $trimmed = $part.Trim()
        if ($trimmed -match '^(?i)CN=(.+)$') {
            return $Matches[1].Trim()
        }
    }

    return $null
}

function Test-OfficialWireGuardSignerSubject {
    param($SignatureLike)

    $signerCertificate = if ($SignatureLike -and $SignatureLike.PSObject.Properties.Name -contains 'SignerCertificate') {
        $SignatureLike.SignerCertificate
    }
    else {
        $SignatureLike
    }

    $normalizedSubject = Get-NormalizedSignerSubject -SignerCertificate $signerCertificate
    if (-not [string]::IsNullOrWhiteSpace($normalizedSubject)) {
        if ($script:OfficialWireGuardSignerSubjects -contains $normalizedSubject.ToLowerInvariant()) {
            return $true
        }

        # EV code-signing certificates carry extra jurisdiction attributes
        # (state, country, business category, incorporation state/country), so the
        # full distinguished name no longer equals the pinned short subjects. Accept
        # when the subject's own common name is an official publisher; the common name
        # is taken from the subject itself, never from a separately supplied identity,
        # so a certificate issued to someone else stays rejected.
        $commonName = Get-SubjectCommonName -Subject $normalizedSubject
        return -not [string]::IsNullOrWhiteSpace($commonName) -and
            ($script:OfficialWireGuardSignerNames -contains $commonName.ToLowerInvariant())
    }

    $publisherIdentity = if ($SignatureLike -and $SignatureLike.PSObject.Properties.Name -contains 'PublisherIdentity') {
        $SignatureLike.PublisherIdentity
    }
    else {
        Get-SignerPublisherIdentity -SignerCertificate $signerCertificate
    }
    $rawSubject = if ($signerCertificate) { $signerCertificate.Subject } else { $null }

    return -not [string]::IsNullOrWhiteSpace($publisherIdentity) -and
        -not [string]::IsNullOrWhiteSpace($rawSubject) -and
        $rawSubject.Trim().ToLowerInvariant() -eq $publisherIdentity.ToLowerInvariant() -and
        $script:OfficialWireGuardSignerNames -contains $publisherIdentity.ToLowerInvariant()
}

function Assert-AuthenticodeSignature {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label,
        [switch]$RequireOfficialWireGuardSigner
    )

    $signature = Get-CodeSignature -Path $Path
    $signerSubject = if ($signature.SignerCertificate) { $signature.SignerCertificate.Subject } else { $null }
    if ($signature.Status -ne 'Valid' -or $null -eq $signature.SignerCertificate) {
        throw "$Label does not have a valid Authenticode signature. Status: $($signature.Status); signer: $signerSubject"
    }

    if ($RequireOfficialWireGuardSigner -and -not (Test-OfficialWireGuardSignerSubject -SignatureLike $signature)) {
        $normalizedSubject = Get-NormalizedSignerSubject -SignerCertificate $signature.SignerCertificate
        $subjectCommonName = Get-SubjectCommonName -Subject $normalizedSubject
        throw "$Label is Authenticode-signed but not by a trusted official WireGuard publisher. Status: $($signature.Status); signer: $signerSubject; normalized: $normalizedSubject; common name: $subjectCommonName"
    }

    return $signature
}

function Test-OfficialWireGuardBinary {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return $false
    }

    $item = Get-Item -LiteralPath $Path
    if ($item.Length -lt 1MB -or $item.VersionInfo.ProductName -notmatch '(?i)WireGuard') {
        return $false
    }

    try {
        Assert-AuthenticodeSignature -Path $Path -Label 'WireGuard executable' -RequireOfficialWireGuardSigner | Out-Null
        return $true
    }
    catch {
        Write-Host "WireGuard candidate rejected: $Path - $($_.Exception.Message)"
        return $false
    }
}
