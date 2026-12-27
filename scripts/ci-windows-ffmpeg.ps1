choco install ffmpeg --no-progress -y
if ($LASTEXITCODE -eq 0 -and (Get-Command ffmpeg -ErrorAction SilentlyContinue)) { exit 0 }
Write-Host "Chocolatey failed; downloading the pinned FFmpeg build"
$name = "ffmpeg-n9.1-7-gb19b76de55-win64-gpl-9.1"
$url = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-29-12-41/$name.zip"
$zip = Join-Path $env:RUNNER_TEMP "ffmpeg.zip"
Invoke-WebRequest -Uri $url -OutFile $zip -MaximumRetryCount 3 -RetryIntervalSec 10
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
if ($hash -ne "46b093e55b410f03e94479fe810a377a123be5339aa55bd61cf3ba9158972183") { throw "FFmpeg checksum mismatch: $hash" }
Expand-Archive $zip -DestinationPath $env:RUNNER_TEMP
Add-Content -Path $env:GITHUB_PATH -Value (Join-Path $env:RUNNER_TEMP "$name\bin")
