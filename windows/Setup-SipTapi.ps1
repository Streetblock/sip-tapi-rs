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

$launcherName = 'StreetblockSip.exe'
$appFiles = 'sip-tapi.exe', 'tapi-probe.exe', $launcherName
$tspName = 'StreetblockSipTapi.tsp'
$sourceTsp = Join-Path $PSScriptRoot $tspName
$systemTsp = Join-Path ([Environment]::SystemDirectory) $tspName
$probe = Join-Path $PSScriptRoot 'tapi-probe.exe'
$linePattern = '(?m)^Streetblock SIP, TAPI device \d+\s*$'

$requiredFiles = if ($MachineOnly) { @('tapi-probe.exe', $tspName) } else { $appFiles + $tspName }
foreach ($name in $requiredFiles) {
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
        $start.CreateNoWindow = $true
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
        if ($null -ne $process) { $process.Dispose() }
    }
}

function Read-WssAccount([string] $Endpoint) {
    $uri = $null
    if (-not [Uri]::TryCreate($Endpoint, [UriKind]::Absolute, [ref] $uri) -or
        $uri.Scheme -ne 'wss' -or -not $uri.Host -or $uri.UserInfo -or $uri.Fragment) {
        throw 'Bitte eine gueltige wss://-URL ohne Anmeldedaten oder Fragment eingeben.'
    }
    $address = (Read-Host 'SIP-Adresse (zum Beispiel sip:telefon@firma.de)').Trim()
    if ($address -notmatch '\Asips?:[^@\s:<>]+@[^@\s<>]+\z') {
        throw 'Die SIP-Adresse braucht einen Benutzernamen und eine Domaene.'
    }
    $account = @{ wss_url = $Endpoint; address = $address; system_tls = $true }
    $auth = (Read-Host 'Benutzername fuer die Anmeldung (Enter nutzt den Namen aus der SIP-Adresse)').Trim()
    if ($auth) {
        $account.auth_user = $auth
    }
    $registrar = (Read-Host 'SIP-Registrar (zum Beispiel sip:firma.de, Enter nutzt die Domaene der SIP-Adresse)').Trim()
    if ($registrar) {
        if ($registrar -notmatch '\Asips?:[^@\s<>]+\z') {
            throw 'Der SIP-Registrar muss eine SIP-Adresse ohne Benutzernamen sein.'
        }
        $account.registrar = $registrar
    }
    return @{ sip = $account; audio_codecs = @('OPUS', 'PCMU', 'PCMA') }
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
        if (Test-Path -LiteralPath $systemTsp) {
            if ((Get-FileHash -LiteralPath $systemTsp).Hash -ne (Get-FileHash -LiteralPath $sourceTsp).Hash) {
                throw "In $systemTsp liegt eine andere Provider-Version. Vor der Registrierung die vorhandene Installation pruefen."
            }
        } else {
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
$client = Join-Path $installDir 'sip-tapi.exe'
$launcher = Join-Path $installDir $launcherName
$configPath = Join-Path $installDir 'config.local.json'
$hasProfile = Test-Path -LiteralPath $configPath -PathType Leaf
$profileChanged = -not $hasProfile
if ($hasProfile) {
    $prompt = 'Sipgate-SIP-ID oder WSS-URL (Enter behaelt das vorhandene Profil)'
    $profileJson = [IO.File]::ReadAllText($configPath)
    $profile = ConvertFrom-Json -InputObject $profileJson
} else {
    $prompt = 'Sipgate-SIP-ID oder WSS-URL des eigenen SIP-Servers'
}
$account = (Read-Host $prompt).Trim()
if ($account -match '\Awss:') {
    $profile = Read-WssAccount $account
    $profileChanged = $true
} elseif ($account -or -not $hasProfile) {
    if ($account -notmatch '\A[A-Za-z0-9._-]{3,48}\z') {
        throw 'Bitte eine Sipgate-SIP-ID oder eine wss://-URL eingeben.'
    }
    $address = 'sip:{0}@sipgate.de' -f $account
    $route = $null
    $isSipgate = ($hasProfile -and [Uri]::TryCreate($profile.sip.wss_url, [UriKind]::Absolute, [ref] $route) -and
        $route.Scheme -eq 'wss' -and $route.Host -in @('sip.sipgate.de', 'sipgate.de') -and
        $profile.sip.address -match '\Asip:[^@]+@sipgate\.de\z')
    if (-not $isSipgate) {
        $profile = @{
            sip = @{ wss_url = 'wss://sip.sipgate.de'; address = $address; auth_user = $account; system_tls = $true }
            audio_codecs = @('OPUS', 'PCMU', 'PCMA')
        }
        $profileChanged = $true
    } elseif ($profile.sip.auth_user -cne $account -and $profile.sip.address -cne $address) {
        $profile.sip.address = $address
        $profile.sip | Add-Member -NotePropertyName auth_user -NotePropertyValue $account -Force
        $profileChanged = $true
    }
}
if ($profileChanged) {
    $profileJson = $profile | ConvertTo-Json -Depth 16
}

$passwordPrompt = if ($profileChanged) {
    'SIP-Passwort des VoIP-Geraets'
} else {
    'SIP-Passwort (Enter behaelt den gespeicherten Eintrag)'
}
$password = Read-Host $passwordPrompt -AsSecureString
try {
    if ($profileChanged -and $password.Length -eq 0) {
        throw 'Fuer das neue SIP-Profil wird ein SIP-Passwort benoetigt.'
    }

    if (Test-Path -LiteralPath $launcher -PathType Leaf) {
        $newLauncher = Join-Path $PSScriptRoot $launcherName
        $stopping = Start-Process -FilePath $newLauncher -ArgumentList '--stop' -PassThru -Wait
        try {
            if ($stopping.ExitCode -ne 0) {
                throw 'Streetblock SIP konnte nicht beendet werden. Beende laufende Gespraeche und versuche es erneut.'
            }
        } finally {
            $stopping.Dispose()
        }
    }
    $sessionId = (Get-Process -Id $PID).SessionId
    $legacy = Get-Process -Name 'sip-tapi' -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $sessionId -and $_.Path -eq $client }
    if ($legacy) {
        throw 'Der installierte SIP-Client laeuft noch in einer Konsole. Dort quit eingeben und Setup erneut starten.'
    }

    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    foreach ($name in $appFiles) {
        $source = Join-Path $PSScriptRoot $name
        $destination = Join-Path $installDir $name
        if (-not (Test-Path -LiteralPath $destination) -or
            (Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
            Copy-Item -LiteralPath $source -Destination $destination -Force
        }
    }

    if ($profileChanged) {
        $candidate = Join-Path $installDir ('config.{0}.json' -f [Guid]::NewGuid().ToString('N'))
        try {
            [IO.File]::WriteAllText($candidate, $profileJson, [Text.UTF8Encoding]::new($false))
            Save-SipCredential $client $candidate $password
            if ($hasProfile) {
                [IO.File]::Replace($candidate, $configPath, [NullString]::Value)
            } else {
                [IO.File]::Move($candidate, $configPath)
            }
        } finally {
            [IO.File]::Delete($candidate)
        }
    } elseif ($password.Length -gt 0) {
        Save-SipCredential $client $configPath $password
    }
} finally {
    $password.Dispose()
}

$shortcutShell = New-Object -ComObject WScript.Shell
function Save-LauncherShortcut([string] $Path, [string] $Arguments = '') {
    $shortcut = $shortcutShell.CreateShortcut($Path)
    $shortcut.TargetPath = $launcher
    $shortcut.WorkingDirectory = $installDir
    $shortcut.Arguments = $Arguments
    $shortcut.WindowStyle = 1
    $shortcut.Save()
}

$programs = [Environment]::GetFolderPath('Programs')
Save-LauncherShortcut (Join-Path $programs 'Streetblock SIP.lnk')
Save-LauncherShortcut (Join-Path $programs 'Streetblock SIP beenden.lnk') '--stop'
$startupLink = Join-Path ([Environment]::GetFolderPath('Startup')) 'Streetblock SIP.lnk'
if ($Autostart -or (Test-Path -LiteralPath $startupLink -PathType Leaf)) {
    Save-LauncherShortcut $startupLink
}

Start-Process -FilePath $launcher -WorkingDirectory $installDir
Write-Host 'Streetblock SIP wurde gestartet und ist im Startmenue verfuegbar.'
Write-Host "Das Startprotokoll liegt in $(Join-Path $installDir 'sip-tapi.log')."
