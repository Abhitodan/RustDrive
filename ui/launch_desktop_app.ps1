# Launches the RustDrive Management Console as a standalone Windows desktop window
# (Edge/Chrome App Mode) decoupled from the RustDrive storage engine.

param(
    [int]$ApiPort = 7878
)

$url = "http://127.0.0.1:$ApiPort/"
$edge = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
if (-not (Test-Path $edge)) { $edge = "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe" }

if (Test-Path $edge) {
    Start-Process -FilePath $edge -ArgumentList "--app=$url", "--window-size=1360,880"
} else {
    Start-Process $url
}
