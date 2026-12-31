# Build the RPM, install it in the Fedora VM, stop the running DeskLink there and start the new one
# The first time it shows a line to paste into the VM, which lets this PC log in. Installing needs the password for sudo: a
# window asks for it, because password questions of ssh don't get the Enter key in AI Terminal
$OutputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)

$vm = 'G:\VM\Fedora\KDE\Fedora 64-bit KDE.vmx'
$user = 'dima'
$vmrun = "${env:ProgramFiles}\VMware\VMware Workstation\vmrun.exe"
# The same login as for rustshot's VM script
$key = Join-Path $env:USERPROFILE '.ssh\rustshot-vm'

function Stop-Deploy($text) {
    Write-Host $text -ForegroundColor Red
    exit 1
}

# Before the build, so a VM which is off is noticed right away. The address can change
$ip = "$(& $vmrun getGuestIPAddress $vm)".Trim()
if ($LASTEXITCODE -ne 0 -or $ip -notmatch '^\d+\.\d+\.\d+\.\d+$') { Stop-Deploy "Can't find the VM, is it running? $ip" }
$to = "$user@$ip"
Write-Host "Fedora VM: $to"

$options = @('-i', $key, '-o', 'IdentitiesOnly=yes', '-o', 'ConnectTimeout=8', '-o', 'HostKeyAlias=rustshot-fedora-vm',
    '-o', 'StrictHostKeyChecking=accept-new', '-o', 'LogLevel=ERROR')

if (-not (Test-Path $key)) {
    Start-Process ssh-keygen -ArgumentList "-q -t ed25519 -N `"`" -C rustshot-deploy -f `"$key`"" -NoNewWindow -Wait
    if (-not (Test-Path $key)) { Stop-Deploy "Could not make the login key." }
}
ssh -q @options -o BatchMode=yes $to true
if ($LASTEXITCODE -ne 0) {
    $public = (Get-Content "$key.pub" -Raw).Trim()
    Write-Host "This PC can't log in to the VM yet. Paste this line into Konsole in the VM, then run this script again:" -ForegroundColor Yellow
    Write-Host ""
    Write-Host "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo '$public' >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && echo OK"
    Write-Host ""
    exit 1
}

# Before the build too. It is only kept in memory
Write-Host "Enter the password of $user in the window which opens now" -ForegroundColor Yellow
$login = Get-Credential -UserName $user -Message "Password in the Fedora VM, to install DeskLink"
if (-not $login) { Stop-Deploy "Canceled." }
$password = $login.GetNetworkCredential().Password

# Run something as root in the VM. PowerShell ends the line like Windows does, sudo would take that as a part of the password
# So would the mark (BOM) it puts at the start when the console is set to UTF-8
function Invoke-Root($command) {
    $password | ssh @options -o BatchMode=yes $to "tr -d '\r' | LC_ALL=C sed '1s/^\xEF\xBB\xBF//' | sudo -k -S -p '' $command"
}
Invoke-Root 'true'
if ($LASTEXITCODE -ne 0) { Stop-Deploy "The password doesn't work for sudo." }

& (Join-Path $PSScriptRoot 'Build Linux RPM.ps1')
if ($LASTEXITCODE -ne 0) { Stop-Deploy "Nothing was changed in the VM." }
$rpm = Get-ChildItem (Join-Path (Split-Path $PSScriptRoot -Parent) 'dist\desklink-*.rpm') | Sort-Object LastWriteTime | Select-Object -Last 1

scp @options -o BatchMode=yes $rpm.FullName "${to}:/tmp/desklink.rpm"
if ($LASTEXITCODE -ne 0) { Stop-Deploy "Could not copy the package." }

Write-Host "Installing $($rpm.Name)"
# Not with rpm, that refuses packages without a signature. dnf does nothing for the same version, unless asked to reinstall
$installed = "$(ssh @options -o BatchMode=yes $to 'rpm -q desklink')".Trim()
$action = if ($installed -eq $rpm.BaseName) { 'reinstall' } else { 'install' }
Invoke-Root "dnf $action -y --disablerepo='*' /tmp/desklink.rpm"
if ($LASTEXITCODE -ne 0) { Stop-Deploy "Could not install the package, the old DeskLink keeps running." }

# The tray icon and any open window. It gets a few seconds to say goodbye to the other PCs. systemd starts it as a part of the desktop, not of this login
ssh @options -o BatchMode=yes $to 'rm -f /tmp/desklink.rpm; pkill -x -u $USER desklink; for i in $(seq 25); do pgrep -x -u $USER desklink >/dev/null || break; sleep 0.2; done; systemd-run --user --quiet --collect /usr/bin/desklink; sleep 1.5; pgrep -a -x -u $USER desklink'
if ($LASTEXITCODE -ne 0) { Stop-Deploy "Installed, but DeskLink doesn't run. Is $user logged in to the desktop of the VM?" }
Write-Host "DONE, $($rpm.BaseName) is running in the VM" -ForegroundColor Green
exit 0
