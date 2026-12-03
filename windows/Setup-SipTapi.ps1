[CmdletBinding()]
param(
    [switch] $Autostart,
    [switch] $MachineOnly
)

$ErrorActionPreference = 'Stop'

if (-not [Environment]::Is64BitProcess -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    throw 'Bitte eine x64-PowerShell unter Windows oeffnen.'
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    $isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
} finally {
    $identity.Dispose()
}

$appFiles = 'sip-tapi.exe', 'tapi-probe.exe'
$tspName = 'StreetblockSipTapi.tsp'
$sourceTsp = Join-Path $PSScriptRoot $tspName
$systemTsp = Join-Path ([Environment]::SystemDirectory) $tspName
$probe = Join-Path $PSScriptRoot 'tapi-probe.exe'
$linePattern = '(?m)^Streetblock SIP, TAPI device \d+\s*$'

foreach ($name in ($appFiles + $tspName)) {
    if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot $name) -PathType Leaf)) {
        throw "In diesem Installationspaket fehlt $name."
    }
}

function Invoke-PilotProbe([string] $Command) {
    $ErrorActionPreference = 'Continue'
    $PSNativeCommandUseErrorActionPreference = $false
    $lines = & $probe $Command 2>&1
    $code = $LASTEXITCODE
    [pscustomobject]@{
        Code = $code
        Output = (($lines | ForEach-Object { $_.ToString() }) -join "`n").Trim()
    }
}

function Test-PilotLine {
    $result = Invoke-PilotProbe 'list'
    if ($result.Code -eq 0 -and $result.Output -match $linePattern) {
        Write-Host $result.Output
        return $true
    }
    if ($result.Code -eq 1 -and $result.Output -match 'find Streetblock SIP line failed \(0x80000042\)') {
        return $false
    }
    throw "TAPI-Leitungen konnten nicht abgefragt werden. $($result.Output)"
}

function Save-SipCredential([string] $Client, [string] $Config, [Security.SecureString] $Password) {
    $utf8 = [Text.UTF8Encoding]::new($false, $true)
    $bstr = [IntPtr]::Zero
    $chars = $null
    $bytes = $null
    $process = $null
    try {
        if ($Password.Length -eq 0 -or $Password.Length -gt 2560) {
            throw 'Die Laenge des SIP-Passworts ist ungueltig.'
        }
        $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($Password)
        $chars = [char[]]::new($Password.Length)
        [Runtime.InteropServices.Marshal]::Copy($bstr, $chars, 0, $chars.Length)
        $bytes = $utf8.GetBytes($chars)
        if ($bytes.Length -gt 2560 -or $bytes -contains 0) {
            throw 'Das SIP-Passwort enthaelt ungueltige Zeichen oder ist zu lang.'
        }

        $start = [Diagnostics.ProcessStartInfo]::new()
        $start.FileName = $Client
        $start.Arguments = ('--config "{0}" --store-credential' -f $Config)
        $start.UseShellExecute = $false
        $start.RedirectStandardInput = $true
        $start.EnvironmentVariables.Remove('SIP_PASSWORD')

        if ($start.PSObject.Properties['StandardInputEncoding']) {
            $start.StandardInputEncoding = $utf8
            $process = [Diagnostics.Process]::Start($start)
        } else {
            # Windows PowerShell's .NET uses Console.InputEncoding for the pipe writer.
            $encoding = [Console]::InputEncoding
            try {
                if ($encoding.GetPreamble().Length) {
                    [Console]::InputEncoding = $utf8
                }
                $process = [Diagnostics.Process]::Start($start)
            } finally {
                if ($encoding.GetPreamble().Length) {
                    [Console]::InputEncoding = $encoding
                }
            }
        }

        $stdin = $process.StandardInput
        try {
            $stdin.BaseStream.Write($bytes, 0, $bytes.Length)
        } finally {
            $stdin.Close()
        }
        $process.WaitForExit()
        if ($process.ExitCode -ne 0) {
            throw "Die Windows-Anmeldeinformationsverwaltung hat das Passwort nicht gespeichert (Exitcode $($process.ExitCode))."
        }
    } finally {
        if ($null -ne $bytes) { [Array]::Clear($bytes, 0, $bytes.Length) }
        if ($null -ne $chars) { [Array]::Clear($chars, 0, $chars.Length) }
        if ($bstr -ne [IntPtr]::Zero) { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr) }
        $Password.Dispose()
        if ($null -ne $process) { $process.Dispose() }
    }
}

if ((Test-Path -LiteralPath $systemTsp) -and
    (Get-FileHash -LiteralPath $systemTsp).Hash -ne (Get-FileHash -LiteralPath $sourceTsp).Hash) {
    throw "In $systemTsp liegt eine andere Provider-Version. Vor dem Austausch die vorhandene Installation pruefen."
}

if ($MachineOnly) {
    if (-not $isAdmin) {
        throw 'Fuer -MachineOnly die PowerShell als Administrator oeffnen.'
    }
    if (-not (Test-PilotLine)) {
        # A registered provider can be temporarily unavailable while TAPI is reinitializing.
        $providerKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Telephony\Providers'
        if (Test-Path -LiteralPath $providerKey) {
            $providers = Get-Item -LiteralPath $providerKey
            try {
                foreach ($entry in $providers.GetValueNames()) {
                    if ($entry -match '^ProviderFileName\d+$' -and
                        [IO.Path]::GetFileName([string] $providers.GetValue($entry)) -eq $tspName) {
                        throw 'Streetblock SIP ist bereits registriert, aber die Leitung fehlt. TAPI-Anwendungen schliessen und Windows bei Bedarf neu starten.'
                    }
                }
            } finally {
                $providers.Dispose()
            }
        }
        if (-not (Test-Path -LiteralPath $systemTsp)) {
            [IO.File]::Copy($sourceTsp, $systemTsp, $false)
        }
        $result = Invoke-PilotProbe 'install'
        if ($result.Code -ne 0) {
            throw "Die TAPI-Registrierung ist fehlgeschlagen. $($result.Output)"
        }
        Write-Host $result.Output
        if (-not (Test-PilotLine)) {
            throw 'Streetblock SIP ist nach der Installation nicht in TAPI sichtbar.'
        }
    }
    return
}

if ($isAdmin) {
    throw 'Bitte das Setup in einer normalen PowerShell des vorgesehenen Windows-Benutzers starten.'
}

if (-not (Test-PilotLine)) {
    $shell = Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'
    $arguments = '-NoProfile -ExecutionPolicy Bypass -File "{0}" -MachineOnly' -f $PSCommandPath
    Write-Host 'Windows fragt jetzt nach Administratorrechten fuer den TAPI-Provider.'
    try {
        $elevated = Start-Process -FilePath $shell -ArgumentList $arguments -Verb RunAs -Wait -PassThru
    } catch {
        throw 'Die Anhebung wurde nicht abgeschlossen. Bei Bedarf Setup-SipTapi.ps1 -MachineOnly in einer Administrator-PowerShell ausfuehren, danach hier erneut starten.'
    }
    try {
        if ($elevated.ExitCode -ne 0 -or -not (Test-PilotLine)) {
            throw 'Die TAPI-Installation war nicht erfolgreich. Die Details zeigt Setup-SipTapi.ps1 -MachineOnly in einer Administrator-PowerShell.'
        }
    } finally {
        $elevated.Dispose()
    }
}

$installDir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Streetblock\SipTapi'
New-Item -ItemType Directory -Path $installDir -Force | Out-Null
foreach ($name in $appFiles) {
    $source = Join-Path $PSScriptRoot $name
    $destination = Join-Path $installDir $name
    if (-not (Test-Path -LiteralPath $destination) -or
        (Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
        Copy-Item -LiteralPath $source -Destination $destination -Force
    }
}

$client = Join-Path $installDir 'sip-tapi.exe'
$configPath = Join-Path $installDir 'config.local.json'
$hasProfile = Test-Path -LiteralPath $configPath -PathType Leaf
if ($hasProfile) {
    $prompt = 'SIP-ID des VoIP-Testgeraets (Enter behaelt das vorhandene Profil)'
    $profileJson = [IO.File]::ReadAllText($configPath)
    $profile = ConvertFrom-Json -InputObject $profileJson
} else {
    $prompt = 'SIP-ID des Sipgate-VoIP-Testgeraets'
    $profile = @{
        sip = @{
            wss_url = 'wss://sip.sipgate.de'
            system_tls = $true
        }
        audio_codecs = @('OPUS', 'PCMU', 'PCMA')
    }
}
$sipId = (Read-Host $prompt).Trim()
if (($sipId -or -not $hasProfile) -and $sipId -notmatch '\A[A-Za-z0-9._-]{3,48}\z') {
    throw 'Bitte die SIP-ID des Testgeraets aus dem Sipgate-Konto eingeben.'
}
if (-not $hasProfile) {
    $profile.sip.address = 'sip:{0}@sipgate.de' -f $sipId
    $profile.sip.auth_user = $sipId
    $profileJson = $profile | ConvertTo-Json -Depth 16
} elseif ($sipId -and $profile.sip.auth_user -cne $sipId -and
    $profile.sip.address -cne ('sip:{0}@sipgate.de' -f $sipId)) {
    $route = [Uri] $profile.sip.wss_url
    if ($route.Scheme -ne 'wss' -or $route.Host -notin @('sip.sipgate.de', 'sipgate.de') -or
        $profile.sip.address -notmatch '\Asip:[^@]+@sipgate\.de\z') {
        throw 'Bei einem eigenen SIP-Endpunkt Enter waehlen, um das bestehende Profil zu behalten.'
    }
    $profile.sip.address = 'sip:{0}@sipgate.de' -f $sipId
    $profile.sip | Add-Member -NotePropertyName auth_user -NotePropertyValue $sipId -Force
    $profileJson = $profile | ConvertTo-Json -Depth 16
}

$candidate = Join-Path $installDir ('config.{0}.json' -f [Guid]::NewGuid().ToString('N'))
try {
    [IO.File]::WriteAllText($candidate, $profileJson, [Text.UTF8Encoding]::new($false))
    Save-SipCredential $client $candidate (Read-Host 'SIP-Passwort des Testgeraets' -AsSecureString)
    if (Test-Path -LiteralPath $configPath) {
        [IO.File]::Replace($candidate, $configPath, [NullString]::Value)
    } else {
        [IO.File]::Move($candidate, $configPath)
    }
} finally {
    [IO.File]::Delete($candidate)
}

$shortcutShell = New-Object -ComObject WScript.Shell
$shortcutFolders = @([Environment]::GetFolderPath('Programs'))
if ($Autostart) {
    $shortcutFolders += [Environment]::GetFolderPath('Startup')
}
foreach ($folder in $shortcutFolders) {
    $shortcut = $shortcutShell.CreateShortcut((Join-Path $folder 'Streetblock SIP.lnk'))
    $shortcut.TargetPath = $client
    $shortcut.WorkingDirectory = $installDir
    $shortcut.Arguments = '--config "{0}"' -f $configPath
    if ($Autostart -and $folder -eq $shortcutFolders[-1]) {
        $shortcut.WindowStyle = 7
    } else {
        $shortcut.WindowStyle = 1
    }
    $shortcut.Save()
}

Write-Host 'Streetblock SIP ist im Startmenue verfuegbar. Das Programm laeuft im normalen Benutzerkonto.'
Write-Host "Client und TAPI-Probe liegen in $installDir."
