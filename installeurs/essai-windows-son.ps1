# Essaie les canaux dans Windows avec le vrai pilote audio, puis le retire.
# Pour la CI seulement : installe un pilote, ajoute des périphériques et change la sortie par défaut.
$ErrorActionPreference = 'Stop'
if ($env:CI -ne 'true') { throw 'Réservé à la CI.' }

# Windows Server laisse le son et le micro éteints.
foreach ($service in 'AudioEndpointBuilder', 'Audiosrv') {
    Set-Service $service -StartupType Automatic
    Start-Service $service
}
foreach ($root in 'HKLM:', 'HKCU:') {
    $key = "$root\SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone"
    foreach ($place in $key, "$key\NonPackaged") {
        New-Item $place -Force | Out-Null
        Set-ItemProperty $place Value Allow
    }
}

function Invoke-Driver([string]$Order) {
    $done = Start-Process target\debug\memento.exe "--pilote $Order" -Wait -PassThru -NoNewWindow
    if ($done.ExitCode) { throw "Pilote audio, $Order : code $($done.ExitCode)" }
}

cargo build --locked
if ($LASTEXITCODE) { exit $LASTEXITCODE }
Invoke-Driver installer
try {
    # Dans cet ordre : Windows garde les noms du premier, que Memento doit alors changer.
    cargo test --locked audio::cable -- --ignored --nocapture --test-threads=1
    $first = $LASTEXITCODE
    cargo test --locked from_the_system -- --ignored --nocapture --test-threads=1
    if ($first -or $LASTEXITCODE) { exit 1 }
} finally {
    Invoke-Driver retirer
}
if (pnputil /enum-drivers | Select-String SynchronousAudioRouter) { throw 'Le pilote est encore là.' }
