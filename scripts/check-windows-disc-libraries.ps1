$archive = Get-ChildItem "$env:RUNNER_TEMP/out/*.zip" | Select-Object -First 1
$package = Join-Path $env:RUNNER_TEMP 'flick-disc-package'
Expand-Archive -LiteralPath $archive.FullName -DestinationPath $package
$exe = Join-Path $package 'Flick/flick.exe'
"FLICK_CI_EXE=$exe" | Out-File -FilePath $env:GITHUB_ENV -Encoding utf8 -Append
$json = & $exe --probe-disc-libraries
$code = $LASTEXITCODE
Write-Host $json
if ($code -ne 0) { throw "Flick could not load its disc libraries ($code)" }
$probe = $json | ConvertFrom-Json
$folder = (Resolve-Path (Split-Path $exe)).Path
foreach ($library in 'libdvdnav', 'libbluray') {
  if (-not $probe.$library.loaded) { throw "$library did not load" }
  $path = [IO.Path]::GetFullPath($probe.$library.path)
  if (-not $path.StartsWith($folder, [StringComparison]::OrdinalIgnoreCase)) {
    throw "$library loaded from $path, not from the package"
  }
  Write-Host "$library $($probe.$library.version) from $path"
}
# BD-J menus need libbluray's Java classes beside it.
$jar = $probe.libbluray.bdj_classes
if (-not $jar) { throw "libbluray's Java classes for BD-J menus are missing" }
$jar = [IO.Path]::GetFullPath($jar)
if (-not $jar.StartsWith($folder, [StringComparison]::OrdinalIgnoreCase)) {
  throw "libbluray's Java classes are at $jar, not in the package"
}
Write-Host "BD-J classes: $jar"
