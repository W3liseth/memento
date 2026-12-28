# Installe Memento sans rien demander, l'ouvre, puis le désinstalle. Pour la CI.
param([Parameter(Mandatory)][string]$Version)
$ErrorActionPreference = 'Stop'

function Test-That([bool]$Condition, [string]$What) {
    if (-not $Condition) { throw "Échec : $What" }
    Write-Output "ok : $What"
}

$silent = '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/CURRENTUSER'
$folder = "$env:LOCALAPPDATA\Programs\Memento"
$exe = "$folder\memento.exe"
$entry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Memento_is1'
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

$setup = Start-Process "target\installeurs\Memento-$Version-Windows.exe" $silent -Wait -PassThru
Test-That ($setup.ExitCode -eq 0) 'installation'
Test-That ((& $exe --version | Out-String).Trim() -eq $Version) 'programme installé'
Test-That ((Get-ItemProperty $entry).DisplayVersion -eq $Version) 'version dans les applications'
Test-That ((Get-ItemProperty $entry).InstallLocation.TrimEnd('\') -eq $folder) 'dossier dans le registre'
Test-That (Test-Path "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Memento.lnk") 'menu Démarrer'

# Le pilote que Memento installe, et lui seul.
function Get-Driver { Get-PnpDevice -Class MEDIA -FriendlyName Memento -PresentOnly -ErrorAction SilentlyContinue }
function Get-Channels {
    # Sans aucun périphérique, la liste est une erreur.
    Get-PnpDevice -Class AudioEndpoint -PresentOnly -ErrorAction SilentlyContinue |
        Where-Object FriendlyName -Like 'Memento *' | ForEach-Object FriendlyName
}
Test-That ((Get-Driver).Status -eq 'OK') 'pilote audio installé'

New-Item -ItemType Directory -Force target\essai | Out-Null
$env:MEMENTO_DATA_DIR = "$env:RUNNER_TEMP\memento"
$app = Start-Process $exe -PassThru -RedirectStandardError target\essai\windows.txt
Start-Sleep 12
Get-Content target\essai\windows.txt
Test-That (-not $app.HasExited) 'Memento reste ouvert'
Test-That ((Get-Process -Id $app.Id).MainWindowHandle -ne 0) 'fenêtre ouverte'
$channels = Get-Channels
Write-Output $channels
foreach ($name in 'Game', 'Chat', 'Media', 'Aux', 'Micro') {
    Test-That ([bool]($channels -like "Memento $name*")) "« Memento $name » dans Windows"
}
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$bounds = [Windows.Forms.SystemInformation]::VirtualScreen
$image = [Drawing.Bitmap]::new($bounds.Width, $bounds.Height)
[Drawing.Graphics]::FromImage($image).CopyFromScreen($bounds.Location, [Drawing.Point]::Empty, $bounds.Size)
$image.Save("$PWD\target\essai\windows.png")
Stop-Process $app
Start-Sleep 2
Test-That (-not (Get-Channels)) 'canaux partis avec Memento'

New-ItemProperty $run -Name Memento -Value 'essai' -Force | Out-Null
Set-Content "$folder\memento.ancien1" 'reste'
Start-Process "$folder\unins000.exe" $silent -Wait
# Le désinstalleur finit dans une copie de lui-même.
for ($i = 0; $i -lt 40 -and (Test-Path $folder); $i++) { Start-Sleep -Milliseconds 500 }
Test-That (-not (Test-Path $folder)) 'dossier retiré'
Test-That (-not (Test-Path $entry)) 'fiche retirée'
Test-That (-not (Get-Driver)) 'pilote audio retiré'
Test-That (-not (pnputil /enum-drivers | Select-String SynchronousAudioRouter)) 'fichiers du pilote retirés'
Test-That ($null -eq (Get-ItemProperty $run).Memento) 'démarrage automatique retiré'
