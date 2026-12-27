$kitRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
$fxc = Get-ChildItem -Path "$kitRoot\*\x64\fxc.exe" -File |
  Sort-Object FullName -Descending |
  Select-Object -First 1
if (-not $fxc) { throw 'Windows SDK fxc.exe is required by GPUI 0.2.2 release builds.' }
"GPUI_FXC_PATH=$($fxc.FullName)" | Out-File -FilePath $env:GITHUB_ENV -Encoding utf8 -Append
